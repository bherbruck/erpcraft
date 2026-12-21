-- Print jobs are claimed before they are sent: 'sending' until a claim
-- runs out, so a job is sent outside any transaction and a server that
-- stops while sending leaves at most the one job in flight to send again.

ALTER TABLE print_job DROP CONSTRAINT print_job_status_check;
ALTER TABLE print_job ADD CONSTRAINT print_job_status_check
    CHECK (status IN ('queued', 'sending', 'sent', 'failed', 'cancelled'));
-- While 'sending': until when the claim holds.
ALTER TABLE print_job ADD COLUMN claimed_until timestamptz;
CREATE INDEX print_job_claimed ON print_job (claimed_until) WHERE status = 'sending';
