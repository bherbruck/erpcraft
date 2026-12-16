-- Notices a person sends themselves no longer count toward the company's
-- hourly limit; each person has a limit of their own, counted by sender.
CREATE INDEX mail_notice_sender_recent ON mail_notice (sent_by, created_at);
