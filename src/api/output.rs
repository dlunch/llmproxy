use std::{collections::HashMap, convert::Infallible};

use axum::{
    Json,
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
};
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::{
    core::{
        ErrorKind, FinishReason, ProviderEvent, ProxyError, ServerToolCall, ServerToolStatus,
        Usage, WebAction,
    },
    gateway::GatewayStream,
};

enum Item {
    Message {
        text: String,
        annotations: Vec<Value>,
    },
    Function {
        id: String,
        name: String,
        arguments: String,
    },
    ServerTool {
        id: String,
        call: ServerToolCall,
        status: &'static str,
    },
}

/// The OpenAI item type of a hosted tool call and the status it reports while running.
fn server_tool_kind(call: &ServerToolCall) -> (&'static str, &'static str) {
    match call {
        ServerToolCall::WebSearch(_) => ("web_search_call", "searching"),
        ServerToolCall::CodeInterpreter { .. } => ("code_interpreter_call", "interpreting"),
    }
}

enum StreamProtocol {
    Chat,
    Responses,
}

struct Output {
    pending_log: Option<StreamProtocol>,
    id: String,
    account_id: uuid::Uuid,
    created: i64,
    model: String,
    items: Vec<Item>,
    message: Option<usize>,
    calls: HashMap<usize, usize>,
    server_tools: HashMap<String, usize>,
    usage: Option<Usage>,
}

impl Output {
    fn new(stream: &GatewayStream, account_id: uuid::Uuid, model: String) -> Self {
        Self {
            pending_log: None,
            id: stream.request_id.to_string(),
            account_id,
            created: stream.created_at.timestamp(),
            model,
            items: Vec::new(),
            message: None,
            calls: HashMap::new(),
            server_tools: HashMap::new(),
            usage: None,
        }
    }

    fn log_stream(&mut self, body: &mut Value) {
        // The client can drop the body immediately after receiving the terminal event.
        self.pending_log = None;
        tracing::info!(event = "api_response", request_id = %self.id, account_id = %self.account_id, body_json = %super::redact_images(body));
    }

    fn item(&self, index: usize, status: &str) -> Value {
        match &self.items[index] {
            Item::Message { text, annotations } => {
                json!({"id": format!("msg_{}_{}", self.id, index), "type":"message", "role":"assistant", "status":status,
                "content":[{"type":"output_text","text":text,"annotations":annotations}]})
            }
            Item::Function {
                id,
                name,
                arguments,
            } => {
                json!({"id":format!("fc_{}_{}",self.id,index),"type":"function_call","call_id":id,"name":name,"arguments":arguments,"status":status})
            }
            Item::ServerTool { id, call, status } => {
                let mut value = json!({"id":id,"type":server_tool_kind(call).0,"status":status});
                match call {
                    ServerToolCall::WebSearch(None) => {}
                    ServerToolCall::WebSearch(Some(action)) => {
                        value["action"] = match action {
                            WebAction::Search { query } => json!({"type":"search","query":query}),
                            WebAction::OpenPage { url } => json!({"type":"open_page","url":url}),
                            WebAction::FindInPage { url, pattern } => {
                                json!({"type":"find_in_page","url":url,"pattern":pattern})
                            }
                        };
                    }
                    ServerToolCall::CodeInterpreter { code } => {
                        value["code"] = json!(code);
                        value["outputs"] = Value::Null;
                    }
                }
                value
            }
        }
    }

    fn response(&self, status: &str) -> Value {
        let item_status = match status {
            "in_progress" => "in_progress",
            "completed" => "completed",
            _ => "incomplete",
        };
        let output: Vec<_> = self
            .items
            .iter()
            .enumerate()
            .map(|(index, _)| self.item(index, item_status))
            .collect();
        let mut response = json!({"id":format!("resp_{}",self.id),"object":"response","created_at":self.created,"model":self.model,
            "status":status,"error":null,"incomplete_details":if status == "incomplete" {json!({"reason":"max_output_tokens"})} else {Value::Null},
            "usage":usage_value(self.usage.as_ref(),true),"store":false});
        response["output"] = Value::Array(output);
        response
    }

    fn chat(&self, finish: Option<&str>) -> Value {
        let mut text = String::new();
        let mut annotations = Vec::new();
        let mut calls = Vec::new();
        for item in &self.items {
            match item {
                Item::Message { text: content, annotations: citations } => {
                    text.push_str(content);
                    annotations.extend(citations.iter().map(|citation| json!({"type":"url_citation","url_citation":{
                        "url":citation["url"],"title":citation["title"],"start_index":citation["start_index"],"end_index":citation["end_index"]
                    }})));
                }
                Item::Function { id, name, arguments } => calls.push(json!({"id":id,"type":"function","function":{"name":name,"arguments":arguments}})),
                Item::ServerTool { .. } => {}
            }
        }
        let mut message = json!({"role":"assistant"});
        message["content"] = if text.is_empty() && !calls.is_empty() {
            Value::Null
        } else {
            Value::String(text)
        };
        if !calls.is_empty() {
            message["tool_calls"] = Value::Array(calls);
        }
        if !annotations.is_empty() {
            message["annotations"] = Value::Array(annotations);
        }
        let mut response = json!({"id":format!("chatcmpl_{}",self.id),"object":"chat.completion","created":self.created,"model":self.model,
            "choices":[{"index":0,"finish_reason":finish}]});
        response["choices"][0]["message"] = message;
        if self.usage.is_some() {
            response["usage"] = usage_value(self.usage.as_ref(), false);
        }
        response
    }

    // Only Responses streaming needs per-delta events; other paths reuse assembly and validation.
    fn apply(&mut self, event: ProviderEvent, emit_events: bool) -> Result<Vec<Value>, ProxyError> {
        let mut events = Vec::new();
        match event {
            ProviderEvent::TextDelta(_) | ProviderEvent::Citation { .. }
                if self.message.is_none() =>
            {
                let index = self.items.len();
                self.items.push(Item::Message {
                    text: String::new(),
                    annotations: Vec::new(),
                });
                self.message = Some(index);
                if emit_events {
                    let mut item = self.item(index, "in_progress");
                    item["content"] = json!([]);
                    events.push(
                        json!({"type":"response.output_item.added","output_index":index,"item":item}),
                    );
                    events.push(json!({"type":"response.content_part.added","output_index":index,"item_id":format!("msg_{}_{}",self.id,index),"content_index":0,
                        "part":{"type":"output_text","text":"","annotations":[]}}));
                }
                events.extend(self.apply(event, emit_events)?);
            }
            ProviderEvent::TextDelta(delta) => {
                let index = self.message.expect("text message was initialized");
                let Item::Message { text, .. } = &mut self.items[index] else {
                    unreachable!()
                };
                text.push_str(&delta);
                if emit_events {
                    let mut event = json!({"type":"response.output_text.delta","output_index":index,"item_id":format!("msg_{}_{}",self.id,index),"content_index":0,"logprobs":[]});
                    event["delta"] = Value::String(delta);
                    events.push(event);
                }
            }
            ProviderEvent::Citation {
                url,
                title,
                start_index,
                end_index,
            } => {
                let index = self.message.expect("text message was initialized");
                let Item::Message { annotations, .. } = &mut self.items[index] else {
                    unreachable!()
                };
                let citation = json!({"type":"url_citation","url":url,"title":title,"start_index":start_index,"end_index":end_index});
                if emit_events {
                    events.push(json!({"type":"response.output_text.annotation.added","output_index":index,"item_id":format!("msg_{}_{}",self.id,index),"content_index":0,"annotation_index":annotations.len(),"annotation":citation}));
                }
                annotations.push(citation);
            }
            ProviderEvent::ToolCallDelta {
                index: call_index,
                mut id,
                mut name,
                arguments,
            } => {
                let index = if let Some(index) = self.calls.get(&call_index) {
                    *index
                } else {
                    let id = id.take().filter(|id| !id.is_empty()).ok_or_else(|| {
                        ProxyError::new(ErrorKind::Upstream, "Function call started without an ID")
                    })?;
                    let name = name.take().filter(|name| !name.is_empty()).ok_or_else(|| {
                        ProxyError::new(ErrorKind::Upstream, "Function call started without a name")
                    })?;
                    let index = self.items.len();
                    self.items.push(Item::Function {
                        id,
                        name,
                        arguments: String::new(),
                    });
                    self.calls.insert(call_index, index);
                    if emit_events {
                        events.push(json!({"type":"response.output_item.added","output_index":index,"item":self.item(index,"in_progress")}));
                    }
                    index
                };
                let Item::Function {
                    id: previous_id,
                    name: previous_name,
                    arguments: value,
                } = &mut self.items[index]
                else {
                    unreachable!()
                };
                if id.is_some_and(|id| id != *previous_id)
                    || name.is_some_and(|name| name != *previous_name)
                {
                    return Err(ProxyError::new(
                        ErrorKind::Upstream,
                        "Function call identity changed during streaming",
                    ));
                }
                value.push_str(&arguments);
                if emit_events && !arguments.is_empty() {
                    let mut event = json!({"type":"response.function_call_arguments.delta","output_index":index,"item_id":format!("fc_{}_{}",self.id,index)});
                    event["delta"] = Value::String(arguments);
                    events.push(event);
                }
            }
            ProviderEvent::ServerTool { id, call, status } => {
                let (kind, running) = server_tool_kind(&call);
                let status = match status {
                    ServerToolStatus::InProgress => "in_progress",
                    ServerToolStatus::Running => running,
                    ServerToolStatus::Completed => "completed",
                    ServerToolStatus::Failed => "failed",
                };
                let index = if let Some(index) = self.server_tools.get(&id) {
                    let Item::ServerTool {
                        call: previous_call,
                        ..
                    } = &mut self.items[*index]
                    else {
                        unreachable!()
                    };
                    // Providers report details once known; later status updates may omit them.
                    if !matches!(
                        call,
                        ServerToolCall::WebSearch(None)
                            | ServerToolCall::CodeInterpreter { code: None }
                    ) {
                        *previous_call = call;
                    }
                    *index
                } else {
                    let index = self.items.len();
                    self.items.push(Item::ServerTool {
                        id: id.clone(),
                        call,
                        status: "in_progress",
                    });
                    self.server_tools.insert(id.clone(), index);
                    if emit_events {
                        events.push(json!({"type":"response.output_item.added","output_index":index,"item":self.item(index,"in_progress")}));
                    }
                    index
                };
                let Item::ServerTool {
                    status: previous_status,
                    ..
                } = &mut self.items[index]
                else {
                    unreachable!()
                };
                *previous_status = status;
                if emit_events {
                    events.push(json!({"type":format!("response.{kind}.{status}"),"output_index":index,"item_id":id}));
                }
            }
            ProviderEvent::Usage(usage) => self.usage = Some(usage),
            ProviderEvent::Image(_) => {
                return Err(ProxyError::new(
                    ErrorKind::Upstream,
                    "Unexpected image output",
                ));
            }
            ProviderEvent::Finished(_) => {
                unreachable!("terminal events are handled by the response serializer")
            }
        }
        Ok(events)
    }

    fn completed_items(&self, status: &str) -> Vec<Value> {
        let mut events = Vec::new();
        for (index, item) in self.items.iter().enumerate() {
            match item {
                Item::Message { text, annotations } => {
                    events.push(json!({"type":"response.output_text.done","output_index":index,"item_id":format!("msg_{}_{}",self.id,index),"content_index":0,"text":text,"logprobs":[]}));
                    events.push(json!({"type":"response.content_part.done","output_index":index,"item_id":format!("msg_{}_{}",self.id,index),"content_index":0,"part":{"type":"output_text","text":text,"annotations":annotations}}));
                }
                Item::Function { name, arguments, .. } => events.push(json!({"type":"response.function_call_arguments.done","output_index":index,"item_id":format!("fc_{}_{}",self.id,index),"name":name,"arguments":arguments})),
                Item::ServerTool { .. } => {}
            }
            events.push(json!({"type":"response.output_item.done","output_index":index,"item":self.item(index,status)}));
        }
        events
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        let mut body = match self.pending_log {
            None => return,
            Some(StreamProtocol::Chat) => {
                let mut body = self.chat(None);
                body["status"] = json!("cancelled");
                body
            }
            Some(StreamProtocol::Responses) => self.response("cancelled"),
        };
        self.log_stream(&mut body);
    }
}

fn chat_finish(reason: &FinishReason) -> &'static str {
    match reason {
        FinishReason::Stop => "stop",
        FinishReason::Length => "length",
        FinishReason::ToolCalls => "tool_calls",
    }
}

fn usage_value(usage: Option<&Usage>, responses: bool) -> Value {
    match usage {
        Some(usage) if responses => {
            json!({"input_tokens":usage.input_tokens,"input_tokens_details":{"cached_tokens":usage.cached_tokens},"output_tokens":usage.output_tokens,"total_tokens":usage.input_tokens.saturating_add(usage.output_tokens)})
        }
        Some(usage) => {
            json!({"prompt_tokens":usage.input_tokens,"prompt_tokens_details":{"cached_tokens":usage.cached_tokens},"completion_tokens":usage.output_tokens,"total_tokens":usage.input_tokens.saturating_add(usage.output_tokens)})
        }
        None => Value::Null,
    }
}

pub(super) async fn collect(
    mut stream: GatewayStream,
    account_id: uuid::Uuid,
    model: String,
    responses: bool,
) -> Result<Response, ProxyError> {
    let mut output = Output::new(&stream, account_id, model);
    while let Some(event) = stream.next().await {
        match event? {
            ProviderEvent::Finished(reason) => {
                let response = if responses {
                    output.response(if matches!(reason, FinishReason::Length) {
                        "incomplete"
                    } else {
                        "completed"
                    })
                } else {
                    output.chat(Some(chat_finish(&reason)))
                };
                tracing::info!(event = "api_response", request_id = %output.id, account_id = %output.account_id, body_json = %response);
                return Ok(Json(response).into_response());
            }
            event => {
                output.apply(event, false)?;
            }
        }
    }
    Err(ProxyError::new(
        ErrorKind::Upstream,
        "Provider stream ended without completion",
    ))
}

pub(super) async fn image(
    mut stream: GatewayStream,
    account_id: uuid::Uuid,
) -> Result<Response, ProxyError> {
    let mut data = None;
    let mut usage = None;
    while let Some(event) = stream.next().await {
        match event? {
            ProviderEvent::Image(image) => data = Some(image),
            ProviderEvent::Usage(value) => usage = Some(value),
            ProviderEvent::Finished(_) => {
                let data = data.ok_or_else(|| {
                    ProxyError::new(ErrorKind::Upstream, "Provider returned no image")
                })?;
                // The payload is megabytes of base64, so the log records only its size.
                tracing::info!(event = "api_response", request_id = %stream.request_id, %account_id, image_bytes = data.len());
                let mut response =
                    json!({"created":stream.created_at.timestamp(),"data":[{"b64_json":data}]});
                if usage.is_some() {
                    response["usage"] = usage_value(usage.as_ref(), true);
                }
                return Ok(Json(response).into_response());
            }
            _ => {}
        }
    }
    Err(ProxyError::new(
        ErrorKind::Upstream,
        "Provider stream ended without completion",
    ))
}

pub(super) async fn chat_stream(
    mut stream: GatewayStream,
    account_id: uuid::Uuid,
    model: String,
    include_usage: bool,
) -> Result<Response, ProxyError> {
    let mut output = Output::new(&stream, account_id, model);
    // The response starts on acceptance so its headers never wait for model output.
    stream.accepted().await?;
    output.pending_log = Some(StreamProtocol::Chat);
    let body = async_stream::stream! {
        let mut initial = json!({"id":format!("chatcmpl_{}",output.id),"object":"chat.completion.chunk","created":output.created,"model":output.model,
            "choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]});
        if include_usage { initial["usage"] = Value::Null; }
        yield Ok::<_, Infallible>(Event::default().data(initial.to_string()));
        let mut failure = loop {
            let event = match stream.next().await {
                Some(Ok(event)) => event,
                Some(Err(error)) => break json!({"error":{"message":error.message,"type":error.kind.as_str(),"code":error.kind.as_str()}}),
                None => break json!({"error":{"message":"Provider stream ended without completion","type":"upstream","code":"upstream"}}),
            };
            let (delta,finish) = match &event {
                ProviderEvent::TextDelta(text) => (json!({"content":text}),None),
                ProviderEvent::ToolCallDelta { index,id,name,arguments } => {
                    let mut call = json!({"index":index,"function":{"arguments":arguments}});
                    if let Some(id) = id { call["id"] = json!(id); call["type"] = json!("function"); }
                    if let Some(name) = name { call["function"]["name"] = json!(name); }
                    (json!({"tool_calls":[call]}),None)
                }
                ProviderEvent::Citation { url,title,start_index,end_index } => (json!({"annotations":[{"type":"url_citation","url_citation":{"url":url,"title":title,"start_index":start_index,"end_index":end_index}}]}),None),
                ProviderEvent::Finished(reason) => (json!({}),Some(chat_finish(reason))),
                ProviderEvent::Usage(_) | ProviderEvent::Image(_) => (Value::Null,None),
                ProviderEvent::ServerTool { .. } => continue,
            };
            if finish.is_none() {
                if let Err(error) = output.apply(event, false) {
                    break json!({"error":{"message":error.message,"type":error.kind.as_str()}});
                }
                if delta.is_null() { continue; }
            }
            let mut chunk = json!({"id":format!("chatcmpl_{}",output.id),"object":"chat.completion.chunk","created":output.created,"model":output.model,
                "choices":[{"index":0,"finish_reason":finish}]});
            chunk["choices"][0]["delta"] = delta;
            if include_usage { chunk["usage"] = Value::Null; }
            yield Ok(Event::default().data(chunk.to_string()));
            if let Some(finish) = finish {
                if include_usage && output.usage.is_some() {
                    yield Ok(Event::default().data(json!({"id":format!("chatcmpl_{}",output.id),"object":"chat.completion.chunk","created":output.created,"model":output.model,"choices":[],"usage":usage_value(output.usage.as_ref(),false)}).to_string()));
                }
                output.log_stream(&mut output.chat(Some(finish)));
                yield Ok(Event::default().data("[DONE]"));
                return;
            }
        };
        let mut response = output.chat(None);
        response["status"] = json!("failed");
        let event = Event::default().data(failure.to_string());
        response["error"] = failure["error"].take();
        output.log_stream(&mut response);
        yield Ok(event);
    };
    // Comment frames keep proxies from closing a stream that is idle while the model works.
    Ok(Sse::new(body)
        .keep_alive(KeepAlive::default())
        .into_response())
}

fn response_event(value: &mut Value, sequence: &mut u64) -> Result<Event, Infallible> {
    value["sequence_number"] = json!(*sequence);
    *sequence += 1;
    Ok(Event::default()
        .event(value["type"].as_str().expect("response event type"))
        .data(value.to_string()))
}

pub(super) async fn responses_stream(
    mut stream: GatewayStream,
    account_id: uuid::Uuid,
    model: String,
) -> Result<Response, ProxyError> {
    let mut output = Output::new(&stream, account_id, model);
    // The response starts on acceptance so its headers never wait for model output.
    stream.accepted().await?;
    output.pending_log = Some(StreamProtocol::Responses);
    let body = async_stream::stream! {
        let mut sequence = 0;
        yield response_event(&mut json!({"type":"response.created","response":output.response("in_progress")}),&mut sequence);
        yield response_event(&mut json!({"type":"response.in_progress","response":output.response("in_progress")}),&mut sequence);
        let (status, response) = loop {
            let events = match stream.next().await {
                Some(Ok(ProviderEvent::Finished(reason))) => {
                    let status = if matches!(reason, FinishReason::Length) { "incomplete" } else { "completed" };
                    for mut event in output.completed_items(status) { yield response_event(&mut event,&mut sequence); }
                    break (status, output.response(status));
                }
                Some(Ok(event)) => output.apply(event, true),
                Some(Err(error)) => Err(error),
                None => Err(ProxyError::new(ErrorKind::Upstream, "Provider stream ended without completion")),
            };
            match events {
                Ok(events) => for mut event in events { yield response_event(&mut event,&mut sequence); },
                Err(error) => {
                    let mut response = output.response("failed");
                    response["error"] = json!({"code":error.kind.as_str(),"message":error.message});
                    break ("failed", response);
                }
            }
        };
        let mut terminal = json!({"type":format!("response.{status}")});
        terminal["response"] = response;
        let event = response_event(&mut terminal, &mut sequence);
        output.log_stream(&mut terminal["response"]);
        yield event;
    };
    // Comment frames keep proxies from closing a stream that is idle while the model works.
    Ok(Sse::new(body)
        .keep_alive(KeepAlive::default())
        .into_response())
}
