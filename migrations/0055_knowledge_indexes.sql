-- Character membership narrows CJK substring searches without requiring a
-- tokenizer or database extension. The query still checks the exact phrase.
CREATE INDEX knowledge_characters ON memory_entries USING gin
    (string_to_array(lower(title || ' ' || content), NULL))
    WHERE title IS NOT NULL AND status='active';
CREATE INDEX knowledge_versions ON memory_entries(agent_id,entry_key,version)
    WHERE title IS NOT NULL;
