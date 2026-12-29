use extism_pdk::config;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::host::{do_http, get_unix_timestamp, host_log};

const YTM_ORIGIN: &str = "https://music.youtube.com";
const SUPPORTED_AUTH_COOKIES: &[&str] = &[
    "SAPISID",
    "__Secure-3PAPISID",
    "__Secure-1PAPISID",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderAccountInfo {
    pub display_name: String,
    #[serde(default)]
    pub handle: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub tier_label: Option<String>,
}

/// Parses a semicolon-delimited HTTP Cookie header into key/value pairs.
pub fn parse_cookie_header(raw: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in raw.split(';') {
        if let Some((k, v)) = pair.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if !key.is_empty() && !val.is_empty() {
                map.insert(key.to_string(), val.to_string());
            }
        }
    }
    map
}

/// Returns the first supported SAPISID auth credential from a cookie header, if present.
pub fn extract_sapisid(cookie_header: &str) -> Option<String> {
    let parsed = parse_cookie_header(cookie_header);
    SUPPORTED_AUTH_COOKIES
        .iter()
        .find_map(|name| parsed.get(*name).cloned())
}

/// Computes `SAPISIDHASH <ts>_<sha1(ts + " " + sapisid + " " + origin)>`.
pub fn compute_sapisidhash(sapisid: &str, origin: &str, unix_secs: u64) -> String {
    let input = format!("{unix_secs} {sapisid} {origin}");
    let digest = sha1_hex(input.as_bytes());
    format!("SAPISIDHASH {unix_secs}_{digest}")
}

/// Reads configured optional cookie, auth_user, and region code (`gl`) from Extism config.
pub fn configured_cookie() -> Option<String> {
    config::get("ytm_cookie")
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn configured_auth_user() -> String {
    config::get("ytm_auth_user")
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "0".to_string())
}

pub fn configured_country() -> String {
    config::get("ytm_country")
        .ok()
        .flatten()
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| s.len() == 2)
        .unwrap_or_else(|| "US".to_string())
}

/// Returns a short non-sensitive fingerprint of the current auth state for cache keying.
pub fn auth_fingerprint() -> String {
    let cookie = configured_cookie().unwrap_or_default();
    let user = configured_auth_user();
    let gl = configured_country();
    if cookie.is_empty() {
        return format!("anon:{gl}");
    }
    let raw = format!("{cookie}|{user}|{gl}");
    let hash = sha1_hex(raw.as_bytes());
    format!("auth:{}:{}", user, &hash[..12])
}

/// Attaches `Cookie`, `Authorization: SAPISIDHASH ...`, `X-Goog-AuthUser`, `Origin`, and `Referer`
/// if a supported cookie is configured. Returns `true` when authenticated headers were added.
pub fn apply_auth_headers(headers: &mut HashMap<String, String>) -> bool {
    let Some(cookie) = configured_cookie() else {
        return false;
    };
    let Some(sapisid) = extract_sapisid(&cookie) else {
        let _ = unsafe {
            host_log("[AUTH] ytm_cookie configured but missing SAPISID/__Secure-3PAPISID; falling back to anonymous".to_string())
        };
        return false;
    };
    let auth_header = compute_sapisidhash(&sapisid, YTM_ORIGIN, get_unix_timestamp());
    headers.insert("Cookie".to_string(), cookie);
    headers.insert("Authorization".to_string(), auth_header);
    headers.insert("X-Goog-AuthUser".to_string(), configured_auth_user());
    headers.insert("Origin".to_string(), YTM_ORIGIN.to_string());
    headers.insert("Referer".to_string(), format!("{YTM_ORIGIN}/"));
    true
}

/// Fetches the signed-in account summary via `account/account_menu`, or `None` when signed out.
pub fn get_account_info_impl() -> extism_pdk::FnResult<String> {
    let Some(cookie) = configured_cookie() else {
        return Ok("null".to_string());
    };
    if extract_sapisid(&cookie).is_none() {
        return Ok("null".to_string());
    }

    let vd = crate::botguard::get_visitor_data().unwrap_or_default();
    let body = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": "1.20260114.03.00",
                "gl": configured_country(),
                "hl": "en",
                "visitorData": vd
            }
        }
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
    if !apply_auth_headers(&mut headers) {
        return Ok("null".to_string());
    }

    let res = do_http(
        "POST",
        "https://music.youtube.com/youtubei/v1/account/account_menu?prettyPrint=false",
        Some(headers),
        Some(body.to_string()),
    )?;
    if res.status == 401 {
        let _ = unsafe { host_log("[AUTH] account_menu returned 401 (expired cookie)".to_string()) };
        return Ok("null".to_string());
    }
    let json: serde_json::Value = serde_json::from_str(&res.body).unwrap_or_default();
    let info = parse_account_menu(&json);
    Ok(serde_json::to_string(&info)?)
}

fn parse_account_menu(json: &serde_json::Value) -> Option<ProviderAccountInfo> {
    let header = json.pointer("/actions/0/openPopupAction/popup/multiPageMenuRenderer/header/activeAccountHeaderRenderer")?;
    let display_name = header
        .pointer("/accountName/runs/0/text")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    let handle = header
        .pointer("/channelHandle/runs/0/text")
        .or_else(|| header.pointer("/email/runs/0/text"))
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let avatar_url = header
        .pointer("/accountPhoto/thumbnails")
        .and_then(|v| v.as_array())
        .and_then(|arr| arr.last())
        .and_then(|t| t["url"].as_str())
        .map(|s| s.to_string());
    let tier_label = header
        .pointer("/manageAccountTitle/runs/0/text")
        .and_then(|v| v.as_str())
        .and_then(|s| if s.to_lowercase().contains("premium") { Some("Premium".to_string()) } else { None });

    Some(ProviderAccountInfo {
        display_name,
        handle,
        avatar_url,
        tier_label,
    })
}

/// Minimal pure-Rust SHA-1 (RFC 3174) returning lowercase hex — zero external crate deps.
pub fn sha1_hex(data: &[u8]) -> String {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64) * 8;
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    format!("{h0:08x}{h1:08x}{h2:08x}{h3:08x}{h4:08x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sha1_rfc_vector() {
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn test_extract_sapisid_and_hash() {
        assert_eq!(extract_sapisid("FOO=bar; SAPISID=abc123; SID=xyz"), Some("abc123".to_string()));
        assert_eq!(extract_sapisid("__Secure-3PAPISID=sec999"), Some("sec999".to_string()));
        assert_eq!(extract_sapisid("SID=only_sid"), None);

        let hash = compute_sapisidhash("abc123", "https://music.youtube.com", 1700000000);
        assert!(hash.starts_with("SAPISIDHASH 1700000000_"));
        assert_eq!(hash.len(), "SAPISIDHASH 1700000000_".len() + 40);
    }

    #[test]
    fn test_parse_account_menu() {
        let fixture = serde_json::json!({
            "actions": [{
                "openPopupAction": {
                    "popup": {
                        "multiPageMenuRenderer": {
                            "header": {
                                "activeAccountHeaderRenderer": {
                                    "accountName": { "runs": [{ "text": "Alex Rivera" }] },
                                    "channelHandle": { "runs": [{ "text": "@alexr" }] },
                                    "accountPhoto": { "thumbnails": [{ "url": "https://img/a.png" }] },
                                    "manageAccountTitle": { "runs": [{ "text": "YouTube Premium" }] }
                                }
                            }
                        }
                    }
                }
            }]
        });
        let parsed = parse_account_menu(&fixture).unwrap();
        assert_eq!(parsed.display_name, "Alex Rivera");
        assert_eq!(parsed.handle.as_deref(), Some("@alexr"));
        assert_eq!(parsed.avatar_url.as_deref(), Some("https://img/a.png"));
        assert_eq!(parsed.tier_label.as_deref(), Some("Premium"));
    }
}
