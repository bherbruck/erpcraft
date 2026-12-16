-- The answers to a comment.
CREATE INDEX comment_parent ON comment (parent_id) WHERE parent_id IS NOT NULL;
