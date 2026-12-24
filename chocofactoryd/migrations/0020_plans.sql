CREATE TABLE plans (
    id TEXT NOT NULL PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects (id),
    title TEXT NOT NULL,
    prompt TEXT NOT NULL,
    ticket TEXT,
    space_id TEXT NOT NULL,
    cwd TEXT NOT NULL,
    paused INTEGER NOT NULL DEFAULT 0,
    cancelled INTEGER NOT NULL DEFAULT 0,
    revision INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);

CREATE TABLE plan_steps (
    plan_id TEXT NOT NULL REFERENCES plans (id),
    id TEXT NOT NULL,
    position INTEGER NOT NULL,
    role TEXT NOT NULL,
    cli TEXT,
    brief TEXT NOT NULL,
    needs TEXT NOT NULL,
    delay TEXT,
    state TEXT NOT NULL CHECK (state IN ('pending', 'starting', 'running', 'blocked', 'done')),
    result TEXT,
    reason TEXT,
    finished_at TEXT,
    session_id TEXT,
    argv TEXT,
    terminal TEXT,
    launch_error TEXT,
    first_opened_at TEXT,
    PRIMARY KEY (plan_id, id)
);

CREATE INDEX idx_plans_project_id ON plans (project_id);
CREATE INDEX idx_plan_steps_state_plan_id ON plan_steps (state, plan_id);
