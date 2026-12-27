-- Partial index for feedgen keyset pagination over published mirrored posts.
CREATE INDEX IF NOT EXISTS idx_record_mappings_published_feed_posts
    ON record_mappings (created_at DESC, at_uri DESC)
    WHERE collection = 'app.bsky.feed.post' AND status = 'published';
