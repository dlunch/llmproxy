-- Historical requests without a token still contribute to account and provider usage.
ALTER TABLE requests DROP COLUMN ip_range_id, DROP COLUMN client_ip;
DROP TABLE account_ip_ranges;
