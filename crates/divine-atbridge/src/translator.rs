//! NIP-71 → ATProto Record Translator
//!
//! Translates verified NIP-71 Nostr events into ATProto `app.bsky.feed.post`
//! records with `app.bsky.embed.video` embeds.

use crate::text_builder::{self, Facet};
use anyhow::Result;
use divine_bridge_types::{BlobRef, NostrEvent};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// ---------------------------------------------------------------------------
// ATProto record types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AtProtoPost {
    #[serde(rename = "$type")]
    pub type_: String, // "app.bsky.feed.post"
    pub text: String,
    #[serde(rename = "createdAt")]
    pub created_at: String, // ISO 8601
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub facets: Vec<Facet>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub langs: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embed: Option<VideoEmbed>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub labels: Option<SelfLabels>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoEmbed {
    #[serde(rename = "$type")]
    pub type_: String, // "app.bsky.embed.video"
    pub video: BlobRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
    #[serde(rename = "aspectRatio", skip_serializing_if = "Option::is_none")]
    pub aspect_ratio: Option<AspectRatio>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub captions: Vec<VideoCaption>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoCaption {
    #[serde(rename = "$type")]
    pub type_: String, // "app.bsky.embed.video#caption"
    pub lang: String,
    pub file: BlobRef,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AspectRatio {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfLabels {
    #[serde(rename = "$type")]
    pub type_: String, // "com.atproto.label.defs#selfLabels"
    pub values: Vec<SelfLabelValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfLabelValue {
    pub val: String,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Get the first value for a given tag name.
fn get_tag<'a>(event: &'a NostrEvent, name: &str) -> Option<&'a str> {
    event
        .tags
        .iter()
        .find(|t| t.len() >= 2 && t[0] == name)
        .map(|t| t[1].as_str())
}

/// Get all values for a given tag name.
fn get_tags<'a>(event: &'a NostrEvent, name: &str) -> Vec<&'a str> {
    event
        .tags
        .iter()
        .filter(|t| t.len() >= 2 && t[0] == name)
        .map(|t| t[1].as_str())
        .collect()
}

/// `com.atproto.label.defs#selfLabels` allows at most this many values.
const MAX_SELF_LABELS: usize = 10;
/// `com.atproto.label.defs#selfLabel` allows at most this many bytes per value.
const MAX_SELF_LABEL_BYTES: usize = 128;

/// Self-label values Bluesky blurs or hides; it ignores values it doesn't know.
const BLUESKY_CONTENT_LABELS: [&str; 4] = ["porn", "sexual", "nudity", "graphic-media"];

/// Collect the distinct content warnings on an event, in tag order.
///
/// Divine clients write the first warning as a NIP-36 `content-warning` tag and
/// every warning as a NIP-32 `["l", "<value>", "content-warning"]` tag, so both
/// forms have to be read to see them all.
fn get_content_warnings(event: &NostrEvent) -> Vec<&str> {
    let mut warnings: Vec<&str> = Vec::new();
    for tag in &event.tags {
        let value = match tag.as_slice() {
            [name, reason, ..] if name == "content-warning" => reason.as_str(),
            [name, label, namespace, ..]
                if name == "l"
                    && namespace == "content-warning"
                    && !label.trim().is_empty()
                    && label.len() <= MAX_SELF_LABEL_BYTES =>
            {
                label.as_str()
            }
            _ => continue,
        };
        if !warnings.contains(&value) {
            warnings.push(value);
        }
    }
    warnings
}

/// A NIP-71 `text-track` caption reference. Divine emits
/// `["text-track", "<vtt url>", "<relay hint>"]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextTrack {
    pub url: String,
    pub lang: String,
}

/// Extract WebVTT caption candidates from a NIP-71 event.
///
/// Only entries whose first value is an http(s) URL are returned. NIP-71
/// text-track tags carry no per-track language, so every track gets the
/// event's ISO-639-1 `l` tag, defaulting to "en".
pub fn get_text_tracks(event: &NostrEvent) -> Vec<TextTrack> {
    let lang = event
        .tags
        .iter()
        .find(|t| t.len() >= 3 && t[0] == "l" && t[2] == "ISO-639-1")
        .map(|t| t[1].clone())
        .unwrap_or_else(|| "en".to_string());

    get_tags(event, "text-track")
        .into_iter()
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .map(|url| TextTrack {
            url: url.to_string(),
            lang: lang.clone(),
        })
        .collect()
}

/// Parse an `imeta` tag to extract a named field.
/// imeta tags look like: ["imeta", "url https://...", "dim 1920x1080", ...]
fn get_imeta_field<'a>(event: &'a NostrEvent, field: &str) -> Option<&'a str> {
    for tag in &event.tags {
        if tag.first().map(|s| s.as_str()) == Some("imeta") {
            for entry in &tag[1..] {
                if let Some(val) = entry
                    .strip_prefix(field)
                    .and_then(|rest| rest.strip_prefix(' '))
                {
                    return Some(val);
                }
            }
        }
    }
    None
}

/// Compute GCD of two numbers.
fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a
}

/// Parse a "WxH" dimension string into an AspectRatio with GCD reduction.
fn parse_aspect_ratio(dim: &str) -> Option<AspectRatio> {
    let (w_str, h_str) = dim.split_once('x')?;
    let w: u32 = w_str.parse().ok()?;
    let h: u32 = h_str.parse().ok()?;
    if w == 0 || h == 0 {
        return None;
    }
    let g = gcd(w, h);
    Some(AspectRatio {
        width: w / g,
        height: h / g,
    })
}

/// Convert a Unix timestamp to ISO 8601 string.
fn unix_to_iso8601(ts: i64) -> String {
    use chrono::{TimeZone, Utc};
    Utc.timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

/// Characters valid in an ATProto rkey.
fn is_valid_rkey_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '.' | '_'
                | '~'
                | ':'
                | '@'
                | '!'
                | '$'
                | '&'
                | '\''
                | '('
                | ')'
                | '*'
                | '+'
                | ','
                | ';'
                | '='
                | '-'
        )
}

/// Check if a string is a valid ATProto rkey.
fn is_valid_rkey(s: &str) -> bool {
    !s.is_empty() && s.len() <= 512 && s.chars().all(is_valid_rkey_char)
}

/// Base32 encode (lowercase, no padding) a SHA-256 hash of the input.
fn base32_hash(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let hash = hasher.finalize();
    // Use RFC 4648 base32 lowercase, no padding, truncated to fit rkey limits
    let encoded = data_encoding::BASE32_NOPAD.encode(&hash);
    encoded.to_ascii_lowercase()
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Derive an rkey for a Nostr event, using the `d` tag if it's a valid rkey,
/// otherwise falling back to a base32-encoded hash.
pub fn derive_rkey(event: &NostrEvent) -> String {
    if let Some(d_tag) = get_tag(event, "d") {
        if !d_tag.is_empty() && is_valid_rkey(d_tag) {
            return d_tag.to_string();
        }
        if !d_tag.is_empty() {
            // d tag exists but has invalid chars — hash it
            return base32_hash(d_tag);
        }
    }
    // No d tag or empty d tag — use event id
    if !event.id.is_empty() && is_valid_rkey(&event.id) {
        return event.id.clone();
    }
    base32_hash(&event.id)
}

/// Translate a NIP-71 Nostr event into an ATProto post record.
pub fn translate_nip71_to_post(event: &NostrEvent, blob_ref: &BlobRef) -> Result<AtProtoPost> {
    let (text, facets) = text_builder::build_post_text(event);
    let created_at = unix_to_iso8601(event.created_at);

    // Alt text: prefer explicit alt tag, fall back to summary
    let alt = get_tag(event, "alt")
        .or_else(|| get_tag(event, "summary"))
        .map(String::from);

    let aspect_ratio = get_imeta_field(event, "dim").and_then(parse_aspect_ratio);

    let embed = Some(VideoEmbed {
        type_: "app.bsky.embed.video".to_string(),
        video: blob_ref.clone(),
        alt,
        aspect_ratio,
        captions: Vec::new(), // populated externally when subtitle blobs are available
    });

    // Content warnings + verification status → self-labels
    let labels = {
        // Verification status (e.g. "verified_mobile" from ProofMode)
        let source_verified =
            get_tag(event, "verification").is_some() || get_tag(event, "proofmode").is_some();

        // Content warnings. More self-labels than the lexicon allows would make
        // the post invalid, so past the limit keep the ones Bluesky acts on.
        let mut warnings = get_content_warnings(event);
        let max_warnings = MAX_SELF_LABELS - usize::from(source_verified);
        if warnings.len() > max_warnings {
            warnings.sort_by_key(|warning| !BLUESKY_CONTENT_LABELS.contains(warning));
            warnings.truncate(max_warnings);
        }
        let mut label_values: Vec<SelfLabelValue> = warnings
            .into_iter()
            .map(|warning| SelfLabelValue {
                val: warning.to_string(),
            })
            .collect();

        if source_verified {
            label_values.push(SelfLabelValue {
                val: "source-verified".to_string(),
            });
        }

        if label_values.is_empty() {
            None
        } else {
            Some(SelfLabels {
                type_: "com.atproto.label.defs#selfLabels".to_string(),
                values: label_values,
            })
        }
    };

    // Language tags from NIP-71 ISO-639-1 labels
    let langs = {
        let lang_values: Vec<String> = event
            .tags
            .iter()
            .filter(|t| t.len() >= 3 && t[0] == "l" && t[2] == "ISO-639-1")
            .map(|t| t[1].clone())
            .collect();
        if lang_values.is_empty() {
            None
        } else {
            Some(lang_values)
        }
    };

    Ok(AtProtoPost {
        type_: "app.bsky.feed.post".to_string(),
        text,
        created_at,
        facets,
        langs,
        embed,
        labels,
    })
}

// ===========================================================================
// Tests
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    fn make_event(content: &str, tags: Vec<Vec<&str>>) -> NostrEvent {
        NostrEvent {
            id: "abc123def456".to_string(),
            pubkey: "pubkey123".to_string(),
            created_at: 1700000000,
            kind: 34235,
            tags: tags
                .into_iter()
                .map(|t| t.into_iter().map(String::from).collect())
                .collect(),
            content: content.to_string(),
            sig: "sig123".to_string(),
        }
    }

    fn make_blob_ref() -> BlobRef {
        BlobRef::new(
            "bafkreiexample".to_string(),
            "video/mp4".to_string(),
            1024000,
        )
    }

    #[test]
    fn text_track_extraction_uses_event_language() {
        let event = make_event(
            "",
            vec![
                vec!["text-track", "https://media.example/abc.vtt", "wss://relay"],
                vec!["L", "ISO-639-1"],
                vec!["l", "pt", "ISO-639-1"],
            ],
        );
        let tracks = get_text_tracks(&event);
        assert_eq!(
            tracks,
            vec![TextTrack {
                url: "https://media.example/abc.vtt".to_string(),
                lang: "pt".to_string(),
            }]
        );
    }

    #[test]
    fn text_track_extraction_defaults_to_english() {
        let event = make_event(
            "",
            vec![vec!["text-track", "https://media.example/abc.vtt"]],
        );
        assert_eq!(get_text_tracks(&event)[0].lang, "en");
    }

    #[test]
    fn text_track_extraction_skips_non_url_entries() {
        let event = make_event(
            "",
            vec![
                vec!["text-track", "not-a-url"],
                vec!["text-track", "https://media.example/ok.vtt"],
            ],
        );
        let tracks = get_text_tracks(&event);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].url, "https://media.example/ok.vtt");
    }

    #[test]
    fn no_text_track_yields_no_tracks() {
        let event = make_event("", vec![vec!["title", "No captions here"]]);
        assert!(get_text_tracks(&event).is_empty());
    }

    #[test]
    fn text_track_extraction_returns_all_tracks() {
        let event = make_event(
            "",
            vec![
                vec!["text-track", "https://media.example/a.vtt"],
                vec!["text-track", "https://media.example/b.vtt"],
            ],
        );
        assert_eq!(get_text_tracks(&event).len(), 2);
    }

    #[test]
    fn full_nip71_event_translation() {
        let event = make_event(
            "",
            vec![
                vec!["title", "Sunset Timelapse"],
                vec!["t", "sunset"],
                vec!["t", "nature"],
                vec![
                    "imeta",
                    "url https://example.com/video.mp4",
                    "dim 1080x1920",
                    "x abc123hash",
                ],
                vec!["alt", "A beautiful sunset timelapse video"],
            ],
        );
        let blob = make_blob_ref();

        let post = translate_nip71_to_post(&event, &blob).unwrap();

        assert_eq!(post.type_, "app.bsky.feed.post");
        assert!(post.text.contains("Sunset Timelapse"));
        assert!(post.text.contains("#sunset"));
        assert!(post.text.contains("#nature"));
        assert_eq!(post.created_at, "2023-11-14T22:13:20Z");

        // Facets for hashtags
        assert_eq!(post.facets.len(), 2);

        // Video embed
        let embed = post.embed.as_ref().unwrap();
        assert_eq!(embed.type_, "app.bsky.embed.video");
        assert_eq!(embed.video.cid(), "bafkreiexample");
        assert_eq!(
            embed.alt.as_deref(),
            Some("A beautiful sunset timelapse video")
        );

        // Aspect ratio: 1080x1920 → GCD 120 → 9x16
        let ar = embed.aspect_ratio.as_ref().unwrap();
        assert_eq!(ar.width, 9);
        assert_eq!(ar.height, 16);

        // Labels: none
        assert!(post.labels.is_none());
        assert!(post.langs.is_none());
    }

    #[test]
    fn content_warning_produces_self_labels() {
        let event = make_event(
            "",
            vec![
                vec!["title", "NSFW Video"],
                vec!["content-warning", "nudity"],
            ],
        );
        let blob = make_blob_ref();

        let post = translate_nip71_to_post(&event, &blob).unwrap();

        let labels = post.labels.as_ref().unwrap();
        assert_eq!(labels.type_, "com.atproto.label.defs#selfLabels");
        assert_eq!(labels.values.len(), 1);
        assert_eq!(labels.values[0].val, "nudity");
    }

    fn self_label_values(tags: Vec<Vec<&str>>) -> Vec<String> {
        translate_nip71_to_post(&make_event("", tags), &make_blob_ref())
            .unwrap()
            .labels
            .map(|labels| labels.values.into_iter().map(|label| label.val).collect())
            .unwrap_or_default()
    }

    #[test]
    fn every_content_warning_label_produces_a_self_label() {
        // Tag layout the Divine app publishes for a video with two warnings.
        let labels = self_label_values(vec![
            vec!["content-warning", "violence"],
            vec!["L", "content-warning"],
            vec!["l", "violence", "content-warning"],
            vec!["l", "porn", "content-warning"],
        ]);
        assert_eq!(labels, ["violence", "porn"]);
    }

    #[test]
    fn nip32_content_warning_is_used_without_a_nip36_reason() {
        let labels = self_label_values(vec![
            vec!["content-warning"],
            vec!["l", "nudity", "content-warning"],
        ]);
        assert_eq!(labels, ["nudity"]);
    }

    #[test]
    fn unrelated_or_unusable_nip32_labels_are_not_self_labels() {
        let too_long = "a".repeat(129);
        let labels = self_label_values(vec![
            vec!["l", "en", "ISO-639-1"],
            vec!["l", "porn"],
            vec!["l", " ", "content-warning"],
            vec!["l", &too_long, "content-warning"],
        ]);
        assert!(labels.is_empty());
    }

    #[test]
    fn self_labels_stay_within_the_lexicon_limit() {
        let mut tags = vec![vec!["verification", "verified_mobile"]];
        for warning in [
            "violence",
            "self-harm",
            "drugs",
            "alcohol",
            "tobacco",
            "gambling",
            "profanity",
            "hate",
            "harassment",
            "spoiler",
            "porn",
        ] {
            tags.push(vec!["l", warning, "content-warning"]);
        }
        let labels = self_label_values(tags);

        assert_eq!(labels.len(), 10);
        assert_eq!(labels[0], "porn");
        assert_eq!(labels[1], "violence");
        assert_eq!(labels[9], "source-verified");
    }

    #[test]
    fn d_tag_used_as_rkey() {
        let event = make_event("", vec![vec!["d", "my-video-slug"]]);
        assert_eq!(derive_rkey(&event), "my-video-slug");
    }

    #[test]
    fn d_tag_with_invalid_chars_falls_back_to_hash() {
        let event = make_event("", vec![vec!["d", "invalid/rkey/with/slashes"]]);
        let rkey = derive_rkey(&event);
        // Should not contain slashes
        assert!(!rkey.contains('/'));
        // Should be valid
        assert!(is_valid_rkey(&rkey));
    }

    #[test]
    fn empty_d_tag_falls_back_to_event_id() {
        let event = make_event("", vec![vec!["d", ""]]);
        // Falls back to event.id which is "abc123def456" — valid rkey
        assert_eq!(derive_rkey(&event), "abc123def456");
    }

    #[test]
    fn no_d_tag_falls_back_to_event_id() {
        let event = make_event("", vec![]);
        assert_eq!(derive_rkey(&event), "abc123def456");
    }

    #[test]
    fn aspect_ratio_gcd_reduction() {
        assert_eq!(
            parse_aspect_ratio("1080x1920"),
            Some(AspectRatio {
                width: 9,
                height: 16
            })
        );
        assert_eq!(
            parse_aspect_ratio("1920x1080"),
            Some(AspectRatio {
                width: 16,
                height: 9
            })
        );
        assert_eq!(
            parse_aspect_ratio("640x480"),
            Some(AspectRatio {
                width: 4,
                height: 3
            })
        );
        assert_eq!(parse_aspect_ratio("0x100"), None);
        assert_eq!(parse_aspect_ratio("invalid"), None);
    }

    #[test]
    fn serialization_matches_atproto_schema() {
        let event = make_event(
            "",
            vec![
                vec!["title", "Test"],
                vec!["imeta", "url https://example.com/v.mp4", "dim 1920x1080"],
                vec!["alt", "Test alt"],
                vec!["t", "test"],
                vec!["content-warning", "graphic"],
            ],
        );
        let blob = make_blob_ref();

        let post = translate_nip71_to_post(&event, &blob).unwrap();
        let json = serde_json::to_value(&post).unwrap();

        // Top-level fields
        assert_eq!(json["$type"], "app.bsky.feed.post");
        assert!(json["createdAt"].is_string());
        assert!(json.get("langs").is_none());

        // Embed structure
        assert_eq!(json["embed"]["$type"], "app.bsky.embed.video");
        assert_eq!(json["embed"]["alt"], "Test alt");
        assert_eq!(json["embed"]["aspectRatio"]["width"], 16);
        assert_eq!(json["embed"]["aspectRatio"]["height"], 9);

        // Blob ref matches ATProto schema
        assert_eq!(json["embed"]["video"]["$type"], "blob");
        assert_eq!(json["embed"]["video"]["ref"]["$link"], "bafkreiexample");
        assert_eq!(json["embed"]["video"]["mimeType"], "video/mp4");
        assert_eq!(json["embed"]["video"]["size"], 1024000);

        // Labels structure
        assert_eq!(json["labels"]["$type"], "com.atproto.label.defs#selfLabels");
        assert_eq!(json["labels"]["values"][0]["val"], "graphic");

        // Facets
        assert!(json["facets"].is_array());
        assert_eq!(
            json["facets"][0]["features"][0]["$type"],
            "app.bsky.richtext.facet#tag"
        );
    }

    #[test]
    fn unix_timestamp_conversion() {
        assert_eq!(unix_to_iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(unix_to_iso8601(1700000000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn rkey_validation() {
        assert!(is_valid_rkey("simple-rkey"));
        assert!(is_valid_rkey("with.dots_and~tilde"));
        assert!(!is_valid_rkey("has/slash"));
        assert!(!is_valid_rkey("has space"));
        assert!(!is_valid_rkey(""));
        // 513-char string should be invalid
        let long = "a".repeat(513);
        assert!(!is_valid_rkey(&long));
        // 512-char string should be valid
        let max = "a".repeat(512);
        assert!(is_valid_rkey(&max));
    }
}
