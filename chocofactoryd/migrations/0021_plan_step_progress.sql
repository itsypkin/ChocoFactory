-- What a step's agent says of its work: the ticket, the pull request and
-- whether it is ready to merge. Saved plans start with nothing set.
ALTER TABLE plan_steps ADD COLUMN ticket_url TEXT;
ALTER TABLE plan_steps ADD COLUMN pr_url TEXT;
ALTER TABLE plan_steps ADD COLUMN ready INTEGER NOT NULL DEFAULT 0;
