BEGIN;

-- Extend tasks phase constraint to support durable WaitingApproval state.
ALTER TABLE tasks DROP CONSTRAINT IF EXISTS tasks_phase_check;
ALTER TABLE tasks
    ADD CONSTRAINT tasks_phase_check
    CHECK (phase IN ('Queued','Running','Waiting','WaitingApproval','Completed','Failed','Cancelled'));

-- Add explicit approval audit columns on app_task_transition_state.
ALTER TABLE app_task_transition_state
    ADD COLUMN IF NOT EXISTS approval_prompt text,
    ADD COLUMN IF NOT EXISTS approval_decision text CHECK (approval_decision IN ('approved','rejected')),
    ADD COLUMN IF NOT EXISTS approved_by text,
    ADD COLUMN IF NOT EXISTS decided_at timestamptz;

COMMIT;
