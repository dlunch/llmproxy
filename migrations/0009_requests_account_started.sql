-- Account-scoped time-range reads use the same single index the inference path already maintains.
DROP INDEX requests_account;
CREATE INDEX requests_account_started ON requests(account_id, started_at);
