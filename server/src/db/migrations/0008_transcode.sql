-- Schema v8.
-- The right to have the server (its GPU) convert videos that the browser
-- cannot play. Off for everybody but administrators until it is granted.

ALTER TABLE permissions ADD COLUMN can_transcode BOOLEAN DEFAULT FALSE;
