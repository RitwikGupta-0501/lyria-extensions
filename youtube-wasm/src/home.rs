use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

use crate::explore::{browse_innertube, parse_duration_ms};
use crate::host::{do_http, get_storage, get_unix_timestamp, host_log, set_storage};
use crate::models::{AlbumItem, ArtistItem, ModuleItem, PlaylistItem, ProviderModule, TrackResult};

const HOME_FEED_CACHE_KEY: &str = "home_feed_cache";
const HOME_FEED_CACHE_TTL_SECS: u64 = 300;
const MAX_HOME_SECTIONS: usize = 6;
const MAX_HOME_ITEMS_PER_SECTION: usize = 20;
const MIN_SECTIONS_BEFORE_CONTINUATION: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ParsedHomeSection {
    id: String,
    title: String,
    subtitle: Option<String>,
    layout: String,
    items: Vec<ModuleItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedHomeFeed {
    fetched_at_secs: u64,
    #[serde(default)]
    auth_fingerprint: String,
    sections: Vec<ParsedHomeSection>,
}

/// Returns up to `MAX_HOME_SECTIONS` anonymous `FEmusic_home` modules for Lyria's Home page.
pub fn get_home_modules() -> Vec<ProviderModule> {
    let sections = fetch_home_sections_cached(false);
    sections
        .into_iter()
        .take(MAX_HOME_SECTIONS)
        .map(|s| ProviderModule {
            id: s.id,
            name: s.title,
            layout: s.layout,
            surface: "home".to_string(),
            subtitle: s.subtitle,
        })
        .collect()
}

/// Returns the cached items for a specific `home:*` module ID.
pub fn fetch_home_module(module_id: &str) -> Vec<ModuleItem> {
    let sections = fetch_home_sections_cached(false);
    sections
        .into_iter()
        .find(|s| s.id == module_id)
        .map(|mut s| {
            s.items.truncate(MAX_HOME_ITEMS_PER_SECTION);
            s.items
        })
        .unwrap_or_default()
}

fn fetch_home_sections_cached(force: bool) -> Vec<ParsedHomeSection> {
    let now = get_unix_timestamp();
    let fingerprint = crate::auth::auth_fingerprint();

    if !force {
        if let Ok(raw) = get_storage(HOME_FEED_CACHE_KEY) {
            if !raw.is_empty() {
                if let Ok(cached) = serde_json::from_str::<CachedHomeFeed>(&raw) {
                    if cached.auth_fingerprint == fingerprint
                        && now.saturating_sub(cached.fetched_at_secs) < HOME_FEED_CACHE_TTL_SECS
                        && !cached.sections.is_empty()
                    {
                        let _ = unsafe {
                            host_log(format!(
                                "[HOME] Cache hit: {} sections (fp={fingerprint})",
                                cached.sections.len()
                            ))
                        };
                        return cached.sections;
                    }
                }
            }
        }
    }

    let _ = unsafe { host_log(format!("[HOME] Fetching FEmusic_home (fp={fingerprint})")) };

    let mut sections = Vec::new();
    let continuation = match browse_innertube("FEmusic_home", None, None) {
        Ok(json) => {
            let (page1, next) = parse_home_page(&json);
            let _ = unsafe {
                host_log(format!(
                    "[HOME] Page 1 parsed {} sections (has_continuation={})",
                    page1.len(),
                    next.is_some()
                ))
            };
            sections.extend(page1);
            next
        }
        Err(e) => {
            let _ = unsafe { host_log(format!("[HOME] Failed to fetch FEmusic_home: {e:?}")) };
            return Vec::new();
        }
    };

    // Fetch at most 1 continuation page if page 1 returned fewer than 4 non-empty sections.
    if sections.len() < MIN_SECTIONS_BEFORE_CONTINUATION {
        if let Some(token) = continuation {
            if let Ok(json) = browse_innertube_continuation(&token) {
                let (page2, _) = parse_home_page(&json);
                let _ = unsafe {
                    host_log(format!("[HOME] Page 2 continuation parsed {} sections", page2.len()))
                };
                sections.extend(page2);
            }
        }
    }

    let deduped = dedup_and_cap_sections(sections);
    let _ = unsafe { host_log(format!("[HOME] Returning {} deduped sections", deduped.len())) };
    if !deduped.is_empty() {
        let payload = CachedHomeFeed {
            fetched_at_secs: now,
            auth_fingerprint: fingerprint,
            sections: deduped.clone(),
        };
        if let Ok(json_str) = serde_json::to_string(&payload) {
            let _ = set_storage(HOME_FEED_CACHE_KEY, &json_str);
        }
    }
    deduped
}

fn browse_innertube_continuation(token: &str) -> extism_pdk::FnResult<serde_json::Value> {
    let vd = crate::botguard::get_visitor_data().unwrap_or_default();
    let body = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": "1.20260114.03.00",
                "gl": crate::auth::configured_country(),
                "hl": "en",
                "visitorData": vd
            }
        },
        "continuation": token
    });

    let mut headers = HashMap::new();
    headers.insert("Content-Type".to_string(), "application/json".to_string());
    headers.insert(
        "User-Agent".to_string(),
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:140.0) Gecko/20100101 Firefox/140.0"
            .to_string(),
    );
    headers.insert("X-YouTube-Client-Name".to_string(), "67".to_string());
    headers.insert("X-YouTube-Client-Version".to_string(), "1.20260114.03.00".to_string());
    headers.insert("X-Goog-Visitor-Id".to_string(), vd);
    let _ = crate::auth::apply_auth_headers(&mut headers);

    let url = format!(
        "https://music.youtube.com/youtubei/v1/browse?ctoken={}&continuation={}&type=next&prettyPrint=false",
        crate::host::url_encode_component(token),
        crate::host::url_encode_component(token)
    );
    let res = do_http("POST", &url, Some(headers), Some(body.to_string()))?;
    Ok(serde_json::from_str(&res.body).unwrap_or_default())
}

fn parse_home_page(json: &serde_json::Value) -> (Vec<ParsedHomeSection>, Option<String>) {
    let section_list = json
        .pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer")
        .or_else(|| json.pointer("/continuationContents/sectionListContinuation"))
        .or_else(|| json.pointer("/contents/sectionListRenderer"));

    let Some(sl) = section_list else {
        return (Vec::new(), None);
    };

    let continuation = sl
        .pointer("/continuations/0/nextContinuationData/continuation")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let mut sections = Vec::new();
    if let Some(contents) = sl["contents"].as_array() {
        for sec in contents {
            if let Some(carousel) = sec.get("musicCarouselShelfRenderer") {
                if let Some(parsed) = parse_carousel_shelf(carousel) {
                    sections.push(parsed);
                }
            } else if let Some(shelf) = sec.get("musicShelfRenderer") {
                if let Some(parsed) = parse_list_shelf(shelf) {
                    sections.push(parsed);
                }
            }
        }
    }

    (sections, continuation)
}

fn parse_carousel_shelf(carousel: &serde_json::Value) -> Option<ParsedHomeSection> {
    let header = carousel.pointer("/header/musicCarouselShelfBasicHeaderRenderer");
    let title = header
        .and_then(|h| h.pointer("/title/runs/0/text"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return None;
    }

    let browse_id = header
        .and_then(|h| h.pointer("/title/runs/0/navigationEndpoint/browseEndpoint/browseId"))
        .or_else(|| header.and_then(|h| h.pointer("/moreContentButton/buttonRenderer/navigationEndpoint/browseEndpoint/browseId")))
        .and_then(|v| v.as_str());

    if is_heard_in_shorts_section(&title, browse_id) {
        return None;
    }

    let subtitle = header
        .and_then(|h| h.pointer("/strapline/runs/0/text"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut items = Vec::new();
    if let Some(contents) = carousel["contents"].as_array() {
        for entry in contents {
            if let Some(two_row) = entry.get("musicTwoRowItemRenderer") {
                if let Some(item) = parse_two_row_item(two_row) {
                    items.push(item);
                }
            } else if let Some(resp) = entry.get("musicResponsiveListItemRenderer") {
                if let Some(item) = parse_responsive_track(resp) {
                    items.push(item);
                }
            }
        }
    }

    if items.is_empty() {
        return None;
    }

    let id_seed = browse_id.unwrap_or(&title);
    Some(ParsedHomeSection {
        id: format!("home:{}", slugify_section_id(id_seed)),
        title,
        subtitle,
        layout: "carousel".to_string(),
        items,
    })
}

fn parse_list_shelf(shelf: &serde_json::Value) -> Option<ParsedHomeSection> {
    let title = shelf
        .pointer("/title/runs/0/text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return None;
    }

    let browse_id = shelf
        .pointer("/title/runs/0/navigationEndpoint/browseEndpoint/browseId")
        .or_else(|| shelf.pointer("/bottomEndpoint/browseEndpoint/browseId"))
        .and_then(|v| v.as_str());

    if is_heard_in_shorts_section(&title, browse_id) {
        return None;
    }

    let mut items = Vec::new();
    if let Some(contents) = shelf["contents"].as_array() {
        for entry in contents {
            if let Some(resp) = entry.get("musicResponsiveListItemRenderer") {
                if let Some(item) = parse_responsive_track(resp) {
                    items.push(item);
                }
            }
        }
    }

    if items.is_empty() {
        return None;
    }

    let id_seed = browse_id.unwrap_or(&title);
    Some(ParsedHomeSection {
        id: format!("home:{}", slugify_section_id(id_seed)),
        title,
        subtitle: None,
        layout: "list".to_string(),
        items,
    })
}

fn parse_two_row_item(r: &serde_json::Value) -> Option<ModuleItem> {
    let title = r
        .pointer("/title/runs/0/text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return None;
    }

    let subtitle = join_runs(r.pointer("/subtitle/runs"));
    let cover = r
        .pointer("/thumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.last())
        .and_then(|t| t["url"].as_str())
        .map(|s| s.to_string());

    if let Some(video_id) = r
        .pointer("/navigationEndpoint/watchEndpoint/videoId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return Some(ModuleItem::Track(TrackResult {
            id: video_id.to_string(),
            title,
            artist: subtitle,
            album: None,
            cover_art_url: cover,
            stream_url: None,
            quality_hint: None,
            duration_ms: None,
            plays: None,
        }));
    }

    let browse_id = r
        .pointer("/navigationEndpoint/browseEndpoint/browseId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())?;

    if browse_id.starts_with("MPREb_") {
        let artist = r
            .pointer("/subtitle/runs")
            .and_then(|v| v.as_array())
            .and_then(|runs| {
                runs.iter()
                    .filter_map(|run| run["text"].as_str())
                    .find(|t| {
                        let trimmed = t.trim();
                        !trimmed.is_empty()
                            && trimmed != "•"
                            && !trimmed.eq_ignore_ascii_case("Album")
                            && !trimmed.eq_ignore_ascii_case("EP")
                            && !trimmed.eq_ignore_ascii_case("Single")
                    })
            })
            .unwrap_or(&subtitle)
            .to_string();
        return Some(ModuleItem::Album(AlbumItem {
            id: browse_id.to_string(),
            title,
            artist,
            year: None,
            cover_art_url: cover,
        }));
    }

    if browse_id.starts_with("UC") {
        return Some(ModuleItem::Artist(ArtistItem {
            id: browse_id.to_string(),
            name: title,
            avatar_url: cover,
            subscribers: (!subtitle.is_empty()).then_some(subtitle),
        }));
    }

    // Default browse item (playlists, mixes, RDCLAK / VL / PL...)
    Some(ModuleItem::Playlist(PlaylistItem {
        id: browse_id.to_string(),
        title,
        author: (!subtitle.is_empty()).then_some(subtitle),
        item_count: None,
        cover_art_url: cover,
    }))
}

fn parse_responsive_track(r: &serde_json::Value) -> Option<ModuleItem> {
    let vid = r
        .pointer("/playlistItemData/videoId")
        .or_else(|| {
            r.pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/watchEndpoint/videoId")
        })
        .or_else(|| r.pointer("/navigationEndpoint/watchEndpoint/videoId"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())?;

    let title = r
        .pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return None;
    }

    let artist = r
        .pointer("/flexColumns/1/musicResponsiveListItemFlexColumnRenderer/text/runs/0/text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();

    let cover = r
        .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.last())
        .and_then(|t| t["url"].as_str())
        .map(|s| s.to_string());

    let dur_ms = r
        .pointer("/fixedColumns/0/musicResponsiveListItemFixedColumnRenderer/text/runs/0/text")
        .and_then(|v| v.as_str())
        .and_then(parse_duration_ms);

    Some(ModuleItem::Track(TrackResult {
        id: vid.to_string(),
        title,
        artist,
        album: None,
        cover_art_url: cover,
        stream_url: None,
        quality_hint: None,
        duration_ms: dur_ms,
        plays: None,
    }))
}

fn join_runs(runs: Option<&serde_json::Value>) -> String {
    let Some(arr) = runs.and_then(|v| v.as_array()) else {
        return String::new();
    };
    arr.iter()
        .filter_map(|r| r["text"].as_str())
        .collect::<Vec<_>>()
        .join("")
        .trim()
        .to_string()
}

pub fn is_heard_in_shorts_section(title: &str, browse_id: Option<&str>) -> bool {
    if let Some(bid) = browse_id {
        let normalized = bid.trim().strip_prefix("VL").unwrap_or(bid.trim());
        if normalized.eq_ignore_ascii_case("SS") || normalized.to_ascii_lowercase().contains("shorts")
        {
            return true;
        }
    }

    let lower = title.to_lowercase();
    let has_shorts_word = lower
        .split(|c: char| !c.is_alphanumeric())
        .any(|tok| tok == "shorts");
    has_shorts_word || title.contains("ショート") || title.contains("쇼츠") || title.contains("शॉर्ट्स")
}

pub fn canonical_home_item_id(item: &ModuleItem) -> String {
    let raw = match item {
        ModuleItem::Track(t) => t.id.as_str(),
        ModuleItem::Album(a) => a.id.as_str(),
        ModuleItem::Playlist(p) => p.id.as_str(),
        ModuleItem::Artist(a) => a.id.as_str(),
        ModuleItem::Genre(g) => g.id.as_str(),
        ModuleItem::Spotlight(s) => s.id.as_str(),
        ModuleItem::Shelf(s) => s.title.as_str(),
    };
    raw.strip_prefix("VL")
        .or_else(|| raw.strip_prefix("MPREb_"))
        .unwrap_or(raw)
        .to_string()
}

fn dedup_and_cap_sections(sections: Vec<ParsedHomeSection>) -> Vec<ParsedHomeSection> {
    let mut out = Vec::new();
    let mut seen_ids = HashSet::new();

    for mut section in sections {
        let mut local_seen = HashSet::new();
        section
            .items
            .retain(|item| local_seen.insert(canonical_home_item_id(item)));
        section.items.truncate(MAX_HOME_ITEMS_PER_SECTION);
        if section.items.is_empty() {
            continue;
        }
        // Ensure unique section IDs across continuation pages
        if !seen_ids.insert(section.id.clone()) {
            continue;
        }
        out.push(section);
        if out.len() >= MAX_HOME_SECTIONS {
            break;
        }
    }
    out
}

fn slugify_section_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_underscore = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_underscore = false;
        } else if !prev_underscore && !out.is_empty() {
            out.push('_');
            prev_underscore = true;
        }
    }
    out.trim_end_matches('_').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shorts_filtering_matches_metrolist_rules() {
        assert!(is_heard_in_shorts_section("Heard in Shorts", None));
        assert!(is_heard_in_shorts_section("Trending", Some("VLSS")));
        assert!(is_heard_in_shorts_section("Popular", Some("FEmusic_shorts")));
        assert!(is_heard_in_shorts_section("ショートで人気", None));
        assert!(!is_heard_in_shorts_section("Shortlist Classics", None));
        assert!(!is_heard_in_shorts_section("Quick picks", Some("FEmusic_quickpicks")));
    }

    #[test]
    fn test_canonical_home_item_id_strips_prefixes() {
        let pl = ModuleItem::Playlist(PlaylistItem {
            id: "VLPL123".to_string(),
            title: "Mix".to_string(),
            author: None,
            item_count: None,
            cover_art_url: None,
        });
        let al = ModuleItem::Album(AlbumItem {
            id: "MPREb_abc".to_string(),
            title: "Album".to_string(),
            artist: "Artist".to_string(),
            year: None,
            cover_art_url: None,
        });
        assert_eq!(canonical_home_item_id(&pl), "PL123");
        assert_eq!(canonical_home_item_id(&al), "abc");
    }

    #[test]
    fn test_parse_home_page_filters_shorts_dedups_and_extracts_continuation() {
        let fixture = serde_json::json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "continuations": [{
                                        "nextContinuationData": {
                                            "continuation": "TOK_PAGE_2"
                                        }
                                    }],
                                    "contents": [
                                        {
                                            "musicCarouselShelfRenderer": {
                                                "header": {
                                                    "musicCarouselShelfBasicHeaderRenderer": {
                                                        "title": { "runs": [{ "text": "Heard in Shorts" }] }
                                                    }
                                                },
                                                "contents": [{
                                                    "musicTwoRowItemRenderer": {
                                                        "title": { "runs": [{ "text": "Viral" }] },
                                                        "navigationEndpoint": { "watchEndpoint": { "videoId": "s1" } }
                                                    }
                                                }]
                                            }
                                        },
                                        {
                                            "musicCarouselShelfRenderer": {
                                                "header": {
                                                    "musicCarouselShelfBasicHeaderRenderer": {
                                                        "title": { "runs": [{ "text": "Featured Mixes" }] },
                                                        "strapline": { "runs": [{ "text": "Curated for you" }] }
                                                    }
                                                },
                                                "contents": [
                                                    {
                                                        "musicTwoRowItemRenderer": {
                                                            "title": { "runs": [{ "text": "Chill Mix" }] },
                                                            "subtitle": { "runs": [{ "text": "YouTube Music" }] },
                                                            "navigationEndpoint": { "browseEndpoint": { "browseId": "VLPL99" } }
                                                        }
                                                    },
                                                    {
                                                        "musicTwoRowItemRenderer": {
                                                            "title": { "runs": [{ "text": "Chill Mix Duplicate" }] },
                                                            "subtitle": { "runs": [{ "text": "YouTube Music" }] },
                                                            "navigationEndpoint": { "browseEndpoint": { "browseId": "PL99" } }
                                                        }
                                                    },
                                                    {
                                                        "musicTwoRowItemRenderer": {
                                                            "title": { "runs": [{ "text": "Midnight LP" }] },
                                                            "subtitle": { "runs": [{ "text": "Album • Artist A" }] },
                                                            "navigationEndpoint": { "browseEndpoint": { "browseId": "MPREb_alb1" } }
                                                        }
                                                    }
                                                ]
                                            }
                                        },
                                        {
                                            "musicShelfRenderer": {
                                                "title": { "runs": [{ "text": "Quick Picks" }] },
                                                "contents": [{
                                                    "musicResponsiveListItemRenderer": {
                                                        "playlistItemData": { "videoId": "vid1" },
                                                        "flexColumns": [
                                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Track One" }] } } },
                                                            { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Artist One" }] } } }
                                                        ],
                                                        "fixedColumns": [
                                                            { "musicResponsiveListItemFixedColumnRenderer": { "text": { "runs": [{ "text": "3:45" }] } } }
                                                        ]
                                                    }
                                                }]
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        });

        let (sections, cont) = parse_home_page(&fixture);
        assert_eq!(cont.as_deref(), Some("TOK_PAGE_2"));
        let deduped = dedup_and_cap_sections(sections);
        assert_eq!(deduped.len(), 2);
        assert_eq!(deduped[0].title, "Featured Mixes");
        assert_eq!(deduped[0].subtitle.as_deref(), Some("Curated for you"));
        assert_eq!(deduped[0].layout, "carousel");
        assert_eq!(deduped[0].items.len(), 2); // VLPL99 & PL99 deduped
        assert_eq!(deduped[1].title, "Quick Picks");
        assert_eq!(deduped[1].layout, "list");
        match &deduped[1].items[0] {
            ModuleItem::Track(t) => assert_eq!(t.duration_ms, Some(225_000)),
            other => panic!("expected Track, got {other:?}"),
        }
    }
}
