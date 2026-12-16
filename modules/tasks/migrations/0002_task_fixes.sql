-- A role's task goes to whoever holds the role in the task's own company:
-- a role held in another company never reaches it. The column that named
-- another company goes.
ALTER TABLE task DROP COLUMN assignee_role_company_id;

-- task.list reads a company's tasks newest first.
CREATE INDEX task_company_created ON task (company_id, created_at DESC, id DESC);
