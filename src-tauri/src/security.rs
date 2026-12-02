use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use base64::{engine::general_purpose::STANDARD, Engine};
use reqwest::{header::LOCATION, redirect::Policy};
use tokio::net::lookup_host;
use url::Url;

use crate::{content_blocking, threat_blocking};

const MAX_REMOTE_IMAGE_BYTES: usize = 10 * 1024 * 1024;
const MAX_REMOTE_IMAGE_TIME: std::time::Duration = std::time::Duration::from_secs(20);

fn remote_image_budget(max_bytes: usize, max_pixels: u64) -> Result<(usize, u64), String> {
    let budget = (
        max_bytes.min(MAX_REMOTE_IMAGE_BYTES),
        max_pixels.min(MAX_IMAGE_PIXELS),
    );
    if budget.0 == 0 || budget.1 == 0 {
        return Err("The message image preview limit has been reached.".into());
    }
    Ok(budget)
}

fn remote_image_chunk_size(current: usize, chunk: usize, limit: usize) -> Option<usize> {
    current.checked_add(chunk).filter(|size| *size <= limit)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProtectionPolicy {
    pub block_advertising_and_tracking: bool,
    pub block_reported_threats: bool,
}

impl ProtectionPolicy {
    #[cfg(test)]
    pub const STRICT: Self = Self {
        block_advertising_and_tracking: true,
        block_reported_threats: true,
    };
}

#[derive(serde::Serialize, Debug, PartialEq)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum RemoteImageResult {
    Loaded {
        #[serde(rename = "dataUrl")]
        data_url: String,
        #[serde(rename = "byteCount")]
        byte_count: usize,
        #[serde(rename = "pixelCount")]
        pixel_count: u64,
    },
    Blocked,
    ReportedThreat,
}

#[derive(serde::Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ExternalLinkCheck {
    pub url: String,
    pub hostname: String,
    pub reported_threat: bool,
}

enum PublicImageTarget {
    Fetch(Url, String, Vec<SocketAddr>),
    Blocked,
    ReportedThreat,
}

pub(crate) struct PublicHttpsTarget {
    pub url: Url,
    pub host: String,
    pub addresses: Vec<SocketAddr>,
}

/// Resolve and pin an HTTPS target before a non-image request. This is the
/// shared SSRF boundary for provider autoconfig.
pub(crate) async fn validate_public_https_url(raw_url: &str) -> Result<PublicHttpsTarget, String> {
    validate_public_https_url_with_resolver(raw_url, |host, port| async move {
        lookup_host((host.as_str(), port))
            .await
            .map(|addresses| addresses.collect())
            .map_err(|_| "Could not resolve the settings server.".to_string())
    })
    .await
}

pub(crate) fn is_localhost_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    let suffix = b".localhost";
    host.eq_ignore_ascii_case("localhost")
        || (host.len() > suffix.len()
            && host.as_bytes()[host.len() - suffix.len()..].eq_ignore_ascii_case(suffix))
}

pub(crate) async fn validate_public_https_url_with_resolver<F, Fut>(
    raw_url: &str,
    resolve: F,
) -> Result<PublicHttpsTarget, String>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<SocketAddr>, String>>,
{
    if raw_url.len() > 16 * 1024 {
        return Err("The settings address is too long.".into());
    }
    let url = Url::parse(raw_url).map_err(|_| "Invalid settings address.".to_string())?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return Err("Only public HTTPS settings can be loaded.".into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "Invalid settings address.".to_string())?
        .to_string();
    if is_localhost_host(&host) {
        return Err("Private-network settings addresses are blocked.".into());
    }
    if url.port_or_known_default() != Some(443) {
        return Err("Settings may only be loaded from the standard HTTPS port.".into());
    }
    let resolved = resolve(host.clone(), 443).await?;
    let mut addresses = Vec::new();
    for address in resolved {
        if !is_public_ip(address.ip()) {
            return Err("Private-network settings addresses are blocked.".into());
        }
        addresses.push(address);
    }
    if addresses.is_empty() {
        return Err("Could not resolve the settings server.".into());
    }
    Ok(PublicHttpsTarget {
        url,
        host,
        addresses,
    })
}

pub async fn fetch_public_image(
    raw_url: &str,
    policy: ProtectionPolicy,
    max_bytes: usize,
    max_pixels: u64,
) -> Result<RemoteImageResult, String> {
    let (max_bytes, max_pixels) = remote_image_budget(max_bytes, max_pixels)?;
    tokio::time::timeout(
        MAX_REMOTE_IMAGE_TIME,
        fetch_public_image_inner(raw_url, policy, max_bytes, max_pixels),
    )
    .await
    .map_err(|_| "The remote image took too long to load.".to_string())?
}

pub fn inspect_external_link(
    raw_url: &str,
    policy: ProtectionPolicy,
) -> Result<ExternalLinkCheck, String> {
    if raw_url.len() > 16 * 1024 {
        return Err("That link is too long.".into());
    }
    let url =
        Url::parse(raw_url).map_err(|_| "That link is not a valid web address.".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Postal Snap can only open ordinary web links.".into());
    }
    let hostname = url
        .host_str()
        .ok_or_else(|| "That link is not a valid web address.".to_string())?
        .to_string();
    Ok(ExternalLinkCheck {
        url: url.as_str().to_string(),
        hostname,
        reported_threat: policy.block_reported_threats && threat_blocking::reports_url(&url),
    })
}

pub fn authorize_external_open(check: &ExternalLinkCheck, open_anyway: bool) -> Result<(), String> {
    if check.reported_threat && !open_anyway {
        return Err(
            "That address was reported as potentially dangerous. Confirm again if you still want to open it."
                .into(),
        );
    }
    Ok(())
}

pub fn is_allowed_image_content_type(content_type: &str) -> bool {
    let normalized = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if normalized == "application/octet-stream" {
        return true;
    }
    normalized.starts_with("image/") && !normalized.contains("svg")
}

pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

const MAX_IMAGE_SIDE: u64 = 16_384;
const MAX_IMAGE_PIXELS: u64 = 40_000_000;

/// Header-only decode budget. Unknown types and unparseable headers fail closed.
pub fn image_within_pixel_limit(bytes: &[u8], mime: &str) -> bool {
    image_pixel_count(bytes, mime, MAX_IMAGE_PIXELS).is_some()
}

pub(crate) fn image_pixel_count(bytes: &[u8], mime: &str, max_pixels: u64) -> Option<u64> {
    let (width, height) = image_dimensions(bytes, mime)?;
    let (width, height) = (u64::from(width), u64::from(height));
    if width == 0 || height == 0 || width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE {
        return None;
    }
    let pixels = width.checked_mul(height)?;
    (pixels <= MAX_IMAGE_PIXELS && pixels <= max_pixels).then_some(pixels)
}

fn image_dimensions(bytes: &[u8], mime: &str) -> Option<(u32, u32)> {
    match mime {
        "image/png" => png_dimensions(bytes),
        "image/gif" => gif_dimensions(bytes),
        "image/jpeg" => jpeg_dimensions(bytes),
        "image/webp" => webp_dimensions(bytes),
        _ => None,
    }
}

fn le_u16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(at..)?.get(..2)?.try_into().ok()?,
    ))
}

fn le_u24(bytes: &[u8], at: usize) -> Option<u32> {
    let raw = bytes.get(at..)?.get(..3)?;
    Some(u32::from(raw[0]) | (u32::from(raw[1]) << 8) | (u32::from(raw[2]) << 16))
}

fn le_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(at..)?.get(..4)?.try_into().ok()?,
    ))
}

fn be_u16(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(
        bytes.get(at..)?.get(..2)?.try_into().ok()?,
    ))
}

fn be_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(at..)?.get(..4)?.try_into().ok()?,
    ))
}

fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") || bytes.get(12..16)? != b"IHDR" {
        return None;
    }
    Some((be_u32(bytes, 16)?, be_u32(bytes, 20)?))
}

fn gif_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return None;
    }
    Some((u32::from(le_u16(bytes, 6)?), u32::from(le_u16(bytes, 8)?)))
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if !bytes.starts_with(&[0xff, 0xd8]) {
        return None;
    }
    let mut pos = 2;
    // Each pass advances by at least two bytes, so the loop is bounded.
    while pos < bytes.len() {
        if bytes[pos] != 0xff {
            return None;
        }
        // Skip fill bytes before the marker code.
        while bytes.get(pos + 1) == Some(&0xff) {
            pos += 1;
        }
        let marker = *bytes.get(pos + 1)?;
        pos += 2;
        match marker {
            0x00 | 0xd9 | 0xda => return None,
            0x01 | 0xd0..=0xd7 => continue,
            0xc0..=0xcf if !matches!(marker, 0xc4 | 0xc8 | 0xcc) => {
                // SOF: length, precision, height, width.
                if be_u16(bytes, pos)? < 8 {
                    return None;
                }
                let height = u32::from(be_u16(bytes, pos + 3)?);
                let width = u32::from(be_u16(bytes, pos + 5)?);
                return Some((width, height));
            }
            _ => {
                let length = usize::from(be_u16(bytes, pos)?);
                if length < 2 {
                    return None;
                }
                pos = pos.checked_add(length)?;
            }
        }
    }
    None
}

fn webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.get(0..4)? != b"RIFF" || bytes.get(8..12)? != b"WEBP" {
        return None;
    }
    let chunk = bytes.get(12..)?;
    let data = chunk.get(8..)?;
    match chunk.get(0..4)? {
        b"VP8 " => {
            // Frame tag, start code, then 14-bit width and height.
            if !matches!(data.get(3..6), Some([0x9d, 0x01, 0x2a])) {
                return None;
            }
            let width = u32::from(le_u16(data, 6)? & 0x3fff);
            let height = u32::from(le_u16(data, 8)? & 0x3fff);
            Some((width, height))
        }
        b"VP8L" => {
            // Signature byte, then 14-bit width-1 and height-1.
            if *data.first()? != 0x2f {
                return None;
            }
            let bits = le_u32(data, 1)?;
            Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
        }
        b"VP8X" => {
            // Flags and reserved bytes, then 24-bit canvas width-1 and height-1.
            Some((le_u24(data, 4)? + 1, le_u24(data, 7)? + 1))
        }
        _ => None,
    }
}

async fn fetch_public_image_inner(
    raw_url: &str,
    policy: ProtectionPolicy,
    max_bytes: usize,
    max_pixels: u64,
) -> Result<RemoteImageResult, String> {
    let mut target = validate_public_url(raw_url, None, policy).await?;
    for _ in 0..5 {
        let (url, host, addresses) = match target {
            PublicImageTarget::Blocked => return Ok(RemoteImageResult::Blocked),
            PublicImageTarget::ReportedThreat => return Ok(RemoteImageResult::ReportedThreat),
            PublicImageTarget::Fetch(url, host, addresses) => (url, host, addresses),
        };
        // Pin this request to the public addresses we validated. Otherwise a
        // second DNS lookup could be rebound to a private network address.
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .no_proxy()
            .timeout(std::time::Duration::from_secs(15))
            .user_agent(concat!(
                "Postal Snap/",
                env!("CARGO_PKG_VERSION"),
                " remote-image-proxy"
            ))
            .resolve_to_addrs(&host, &addresses)
            .build()
            .map_err(|_| "Could not create a secure image request.".to_string())?;
        let mut response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|_| "Could not load this remote image.".to_string())?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| "The image server returned an unsafe redirect.".to_string())?;
            let redirected = url
                .join(location)
                .map_err(|_| "The image server returned an unsafe redirect.".to_string())?;
            target = validate_public_url(redirected.as_str(), Some(url.scheme()), policy).await?;
            continue;
        }
        if !response.status().is_success() {
            return Err("The image server did not return an image.".into());
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .split(';')
            .next()
            .unwrap_or("application/octet-stream")
            .trim()
            .to_ascii_lowercase();
        if !is_allowed_image_content_type(&content_type) {
            return Err("The remote resource is not a supported image.".into());
        }
        if response
            .content_length()
            .is_some_and(|size| size > max_bytes as u64)
        {
            return Err("The remote image is too large.".into());
        }
        let mut bytes = Vec::with_capacity(
            response
                .content_length()
                .unwrap_or_default()
                .min(max_bytes as u64) as usize,
        );
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "Could not read this remote image.".to_string())?
        {
            if remote_image_chunk_size(bytes.len(), chunk.len(), max_bytes).is_none() {
                return Err("The remote image is too large.".into());
            }
            bytes
                .try_reserve_exact(chunk.len())
                .map_err(|_| "Could not load this remote image.".to_string())?;
            bytes.extend_from_slice(&chunk);
        }
        let sniffed = detect_image_mime(&bytes)
            .ok_or_else(|| "The remote resource is not a supported image.".to_string())?;
        let pixel_count = image_pixel_count(&bytes, sniffed, max_pixels)
            .ok_or_else(|| "The remote image exceeds the message preview limit.".to_string())?;
        let byte_count = bytes.len();
        let prefix = format!("data:{sniffed};base64,");
        let encoded_len = bytes.len().div_ceil(3) * 4;
        let mut data_url = String::with_capacity(prefix.len() + encoded_len);
        data_url.push_str(&prefix);
        STANDARD.encode_string(&bytes, &mut data_url);
        return Ok(RemoteImageResult::Loaded {
            data_url,
            byte_count,
            pixel_count,
        });
    }
    Err("The image server redirected too many times.".into())
}

async fn validate_public_url(
    raw_url: &str,
    previous_scheme: Option<&str>,
    policy: ProtectionPolicy,
) -> Result<PublicImageTarget, String> {
    validate_public_url_with_resolver(raw_url, previous_scheme, policy, |host, port| async move {
        lookup_host((host.as_str(), port))
            .await
            .map(|addresses| addresses.collect())
            .map_err(|_| "Could not resolve the image server.".to_string())
    })
    .await
}

async fn validate_public_url_with_resolver<F, Fut>(
    raw_url: &str,
    previous_scheme: Option<&str>,
    policy: ProtectionPolicy,
    resolve: F,
) -> Result<PublicImageTarget, String>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = Result<Vec<SocketAddr>, String>>,
{
    if raw_url.len() > 16 * 1024 {
        return Err("The image address is too long.".into());
    }
    let url = Url::parse(raw_url).map_err(|_| "Invalid image address.".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Only public HTTP(S) images can be loaded.".into());
    }
    if previous_scheme == Some("https") && url.scheme() != "https" {
        return Err("The image server returned an unsafe redirect.".into());
    }
    let host = url
        .host_str()
        .ok_or_else(|| "Invalid image address.".to_string())?
        .to_string();
    if is_localhost_host(&host) {
        return Err("Private-network images are blocked.".into());
    }
    let port = url
        .port_or_known_default()
        .ok_or_else(|| "Invalid image address.".to_string())?;
    if !matches!(port, 80 | 443) {
        return Err("Images may only be loaded from standard web ports.".into());
    }
    if policy.block_reported_threats && threat_blocking::reports_url(&url) {
        return Ok(PublicImageTarget::ReportedThreat);
    }
    if policy.block_advertising_and_tracking && content_blocking::blocks_image(&url).await? {
        return Ok(PublicImageTarget::Blocked);
    }
    let resolved = resolve(host.clone(), port).await?;
    let mut addresses = Vec::new();
    for address in resolved {
        if !is_public_ip(address.ip()) {
            return Err("Private-network images are blocked.".into());
        }
        addresses.push(address);
    }
    if addresses.is_empty() {
        return Err("Could not resolve the image server.".into());
    }
    Ok(PublicImageTarget::Fetch(url, host, addresses))
}

pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [first, second, third, _] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_unspecified()
        || first == 0
        || first >= 224
        || first == 100 && (64..=127).contains(&second)
        || first == 192 && second == 0 && third == 0
        || first == 192 && second == 0 && third == 2
        || first == 192 && second == 88 && third == 99
        || first == 198 && matches!(second, 18 | 19)
        || first == 198 && second == 51 && third == 100
        || first == 203 && second == 0 && third == 113)
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4() {
        return is_public_v4(mapped);
    }
    let segments = ip.segments();
    // IPv4-Translated address ::ffff:0:a.b.c.d (RFC 6052 / RFC 6144)
    if segments[0] == 0
        && segments[1] == 0
        && segments[2] == 0
        && segments[3] == 0
        && segments[4] == 0xffff
        && segments[5] == 0
    {
        let v4 = Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            (segments[6] & 0xff) as u8,
            (segments[7] >> 8) as u8,
            (segments[7] & 0xff) as u8,
        );
        return is_public_v4(v4);
    }
    // NAT64 Well-Known Prefix 64:ff9b::/96 (RFC 6052) and Local-Use 64:ff9b:1::/48 (RFC 8215)
    if segments[0] == 0x0064 && segments[1] == 0xff9b {
        if segments[2] == 0 && segments[3] == 0 && segments[4] == 0 && segments[5] == 0 {
            let v4 = Ipv4Addr::new(
                (segments[6] >> 8) as u8,
                (segments[6] & 0xff) as u8,
                (segments[7] >> 8) as u8,
                (segments[7] & 0xff) as u8,
            );
            return is_public_v4(v4);
        }
        if segments[2] == 1 {
            return false;
        }
    }
    // 6to4 prefix 2002::/16
    if segments[0] == 0x2002 {
        let v4 = Ipv4Addr::new(
            (segments[1] >> 8) as u8,
            (segments[1] & 0xff) as u8,
            (segments[2] >> 8) as u8,
            (segments[2] & 0xff) as u8,
        );
        return is_public_v4(v4);
    }
    // Teredo 2001:0000::/32
    if segments[0] == 0x2001 && segments[1] == 0x0000 {
        return false;
    }
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (segments[0] & 0xfe00) == 0xfc00
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] & 0xffc0) == 0xfec0
        || segments[0] == 0x0100
        || (segments[0] == 0x2001 && segments[1] == 0x0db8)
        || (segments[0] == 0x2001 && segments[1] == 0x0002)
        || (segments[0] == 0x2001 && (segments[1] & 0xfff0) == 0x0010)
        || (segments[0] == 0x2001 && (segments[1] & 0xfff0) == 0x0020)
        // Documentation prefix 3fff::/20 (RFC 9637) and SRv6 SIDs 5f00::/16.
        || (segments[0] == 0x3fff && (segments[1] & 0xf000) == 0)
        || segments[0] == 0x5f00)
}

/// Unicode format/bidirectional controls that can spoof attachment names.
fn is_format_control(character: char) -> bool {
    matches!(
        character,
        '\u{00ad}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0001}'
            | '\u{e0020}'..='\u{e007f}'
    )
}

pub fn safe_filename(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .filter(|character| {
            !character.is_control()
                && !is_format_control(*character)
                && !matches!(
                    character,
                    '/' | '\\' | ':' | '\0' | '<' | '>' | '"' | '|' | '?' | '*'
                )
        })
        .take(180)
        .collect();
    let cleaned = cleaned.trim().trim_matches('.');
    let upper = cleaned.to_ascii_uppercase();
    let stem = upper.split('.').next().unwrap_or(&upper);
    let is_dos_reserved = matches!(
        stem,
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if cleaned.is_empty() || is_dos_reserved {
        if is_dos_reserved {
            format!("attachment_{cleaned}")
        } else {
            "attachment".into()
        }
    } else {
        cleaned.into()
    }
}

pub fn redact_error(_error: &dyn std::fmt::Display, action: &str) -> String {
    format!("{action} failed. Check the mail server, password, and internet connection.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn blocks_tracking_images_before_dns_including_redirect_targets() {
        for previous_scheme in [None, Some("https")] {
            let target = validate_public_url_with_resolver(
                "https://images.example.test/email/track/pixel.gif",
                previous_scheme,
                ProtectionPolicy::STRICT,
                |_, _| async { panic!("Blocked images must never resolve DNS") },
            )
            .await
            .unwrap();
            assert!(matches!(target, PublicImageTarget::Blocked));
        }
        assert_eq!(
            fetch_public_image(
                "https://images.example.test/email/track/pixel.gif",
                ProtectionPolicy::STRICT,
                MAX_REMOTE_IMAGE_BYTES,
                MAX_IMAGE_PIXELS,
            )
            .await
            .unwrap(),
            RemoteImageResult::Blocked,
        );
    }

    #[tokio::test]
    async fn blocks_reported_threat_images_before_dns_including_redirect_targets() {
        let domain = crate::threat_blocking::test_listed_domain();
        let url = format!("https://{domain}/family/photo.jpg");
        for previous_scheme in [None, Some("https")] {
            let target = validate_public_url_with_resolver(
                &url,
                previous_scheme,
                ProtectionPolicy::STRICT,
                |_, _| async { panic!("Reported-threat images must never resolve DNS") },
            )
            .await
            .unwrap();
            assert!(matches!(target, PublicImageTarget::ReportedThreat));
        }
        assert_eq!(
            fetch_public_image(
                &url,
                ProtectionPolicy::STRICT,
                MAX_REMOTE_IMAGE_BYTES,
                MAX_IMAGE_PIXELS,
            )
            .await
            .unwrap(),
            RemoteImageResult::ReportedThreat,
        );
    }

    #[tokio::test]
    async fn filtering_preserves_url_and_dns_safety_checks() {
        for url in [
            "file:///photo.png",
            "https://name:password@images.example.test/photo.jpg",
            "https://localhost/photo.jpg",
            "https://images.example.test:8080/photo.jpg",
            "http://images.example.test/photo.jpg",
        ] {
            assert!(validate_public_url_with_resolver(
                url,
                Some("https"),
                ProtectionPolicy::STRICT,
                |_, _| async { panic!("Unsafe image URL must never resolve DNS") },
            )
            .await
            .is_err());
        }
        for addresses in [
            vec!["127.0.0.1:443"],
            vec!["8.8.8.8:443", "10.0.0.1:443"],
            vec![],
        ] {
            assert!(validate_public_url_with_resolver(
                "https://images.example.test/photo.jpg",
                None,
                ProtectionPolicy::STRICT,
                |_, _| async {
                    Ok(addresses
                        .iter()
                        .map(|value| value.parse().unwrap())
                        .collect())
                },
            )
            .await
            .is_err());
        }
        let target = validate_public_url_with_resolver(
            "https://images.example.test/photo.jpg?signature=synthetic",
            None,
            ProtectionPolicy::STRICT,
            |host, port| async move {
                assert_eq!(host, "images.example.test");
                assert_eq!(port, 443);
                Ok(vec!["8.8.8.8:443".parse().unwrap()])
            },
        )
        .await
        .unwrap();
        let PublicImageTarget::Fetch(parsed, _, addresses) = target else {
            panic!("safe image URL should be fetchable");
        };
        assert_eq!(parsed.query(), Some("signature=synthetic"));
        assert_eq!(
            addresses,
            vec!["8.8.8.8:443".parse::<SocketAddr>().unwrap()]
        );
    }

    #[test]
    fn inspects_external_links_without_claiming_they_are_safe() {
        let clean = inspect_external_link(
            "https://Library.example.test/hours",
            ProtectionPolicy::STRICT,
        )
        .unwrap();
        assert_eq!(clean.hostname, "library.example.test");
        assert!(!clean.reported_threat);
        assert!(clean.url.starts_with("https://"));

        let domain = crate::threat_blocking::test_listed_domain();
        let reported = inspect_external_link(
            &format!("https://mail.{domain}/login"),
            ProtectionPolicy::STRICT,
        )
        .unwrap();
        assert_eq!(reported.hostname, format!("mail.{domain}"));
        assert!(reported.reported_threat);
        let allowed = inspect_external_link(
            &format!("https://mail.{domain}/login"),
            ProtectionPolicy {
                block_advertising_and_tracking: true,
                block_reported_threats: false,
            },
        )
        .unwrap();
        assert!(!allowed.reported_threat);

        assert!(inspect_external_link(
            "https://name:password@library.example.test/hours",
            ProtectionPolicy::STRICT
        )
        .is_err());
        assert!(inspect_external_link("javascript:alert(1)", ProtectionPolicy::STRICT).is_err());
        let idn =
            inspect_external_link("https://xn--pple-43d.com/", ProtectionPolicy::STRICT).unwrap();
        assert_eq!(idn.hostname, "xn--pple-43d.com");
        authorize_external_open(&reported, false).unwrap_err();
        authorize_external_open(&reported, true).unwrap();
        authorize_external_open(&clean, false).unwrap();
    }

    #[test]
    fn image_magic_bytes_are_required() {
        assert_eq!(
            detect_image_mime(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(detect_image_mime(b"<html>not an image"), None);
        assert_eq!(detect_image_mime(b"GIF89a...."), Some("image/gif"));
    }

    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes
    }

    fn gif_header(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = b"GIF89a".to_vec();
        bytes.extend_from_slice(&width.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());
        bytes.extend_from_slice(&[0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0x3b]);
        bytes
    }

    fn jpeg_with_sof(width: u16, height: u16) -> Vec<u8> {
        let mut bytes = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10];
        bytes.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        bytes.extend_from_slice(&[0xff, 0xc0, 0x00, 0x11, 8]);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
        bytes.extend_from_slice(&[0xff, 0xd9]);
        bytes
    }

    fn webp_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut bytes = kind.to_vec();
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(data);
        let mut riff = b"RIFF".to_vec();
        riff.extend_from_slice(&(4 + bytes.len() as u32).to_le_bytes());
        riff.extend_from_slice(b"WEBP");
        riff.extend_from_slice(&bytes);
        riff
    }

    fn webp_vp8(width: u16, height: u16) -> Vec<u8> {
        let mut data = vec![0, 0, 0, 0x9d, 0x01, 0x2a];
        data.extend_from_slice(&width.to_le_bytes());
        data.extend_from_slice(&height.to_le_bytes());
        webp_chunk(b"VP8 ", &data)
    }

    fn webp_vp8l(width: u32, height: u32) -> Vec<u8> {
        let bits = (width - 1) | ((height - 1) << 14);
        let mut data = vec![0x2f];
        data.extend_from_slice(&bits.to_le_bytes());
        webp_chunk(b"VP8L", &data)
    }

    fn webp_vp8x(width: u32, height: u32) -> Vec<u8> {
        let mut data = vec![0x10, 0, 0, 0];
        data.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
        data.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
        webp_chunk(b"VP8X", &data)
    }

    #[test]
    fn png_dimensions_are_bounded_before_decode() {
        assert!(image_within_pixel_limit(&png_header(16, 16), "image/png"));
        assert!(image_within_pixel_limit(
            &png_header(16_384, 2_441),
            "image/png"
        ));
        assert!(!image_within_pixel_limit(
            &png_header(16_384, 2_442),
            "image/png"
        ));
        assert!(!image_within_pixel_limit(
            &png_header(16_385, 1),
            "image/png"
        ));
        assert!(!image_within_pixel_limit(
            &png_header(100_000, 100_000),
            "image/png"
        ));
        assert!(!image_within_pixel_limit(
            &png_header(u32::MAX, u32::MAX),
            "image/png"
        ));
        assert!(!image_within_pixel_limit(&png_header(0, 16), "image/png"));
        assert!(!image_within_pixel_limit(&png_header(16, 0), "image/png"));
    }

    #[test]
    fn png_truncated_or_wrong_chunk_is_rejected() {
        let full = png_header(16, 16);
        assert!(!image_within_pixel_limit(&full[..8], "image/png"));
        assert!(!image_within_pixel_limit(&full[..20], "image/png"));
        let mut idat = full.clone();
        idat[12..16].copy_from_slice(b"IDAT");
        assert!(!image_within_pixel_limit(&idat, "image/png"));
    }

    #[test]
    fn gif_logical_screen_is_bounded() {
        assert!(image_within_pixel_limit(&gif_header(320, 240), "image/gif"));
        assert!(!image_within_pixel_limit(
            &gif_header(65_535, 65_535),
            "image/gif"
        ));
        assert!(!image_within_pixel_limit(&gif_header(0, 240), "image/gif"));
        assert!(!image_within_pixel_limit(&gif_header(320, 0), "image/gif"));
        assert!(!image_within_pixel_limit(b"GIF89a\x10", "image/gif"));
    }

    #[test]
    fn jpeg_sof_is_bounded_and_required() {
        assert!(image_within_pixel_limit(
            &jpeg_with_sof(16, 16),
            "image/jpeg"
        ));
        assert!(!image_within_pixel_limit(
            &jpeg_with_sof(60_000, 60_000),
            "image/jpeg"
        ));
        assert!(!image_within_pixel_limit(
            &jpeg_with_sof(0, 16),
            "image/jpeg"
        ));
        // Fill bytes before a marker are legal.
        let mut filled = vec![0xff, 0xd8, 0xff, 0xff];
        filled.extend_from_slice(&jpeg_with_sof(16, 16)[2..]);
        assert!(image_within_pixel_limit(&filled, "image/jpeg"));
    }

    #[test]
    fn jpeg_without_sof_or_with_bad_segments_is_rejected() {
        // SOI, DQT, EOI: no frame header.
        assert!(!image_within_pixel_limit(
            &[0xff, 0xd8, 0xff, 0xdb, 0x00, 0x03, 0x00, 0xff, 0xd9],
            "image/jpeg"
        ));
        // SOS before SOF.
        assert!(!image_within_pixel_limit(
            &[0xff, 0xd8, 0xff, 0xda, 0x00, 0x02],
            "image/jpeg"
        ));
        // DHT (C4) is not a frame marker, even when its payload looks like SOF0.
        assert!(!image_within_pixel_limit(
            &[0xff, 0xd8, 0xff, 0xc4, 0x00, 0x04, 0xff, 0xc0, 0xff, 0xd9],
            "image/jpeg"
        ));
        // Segment length zero or past the end of the buffer.
        assert!(!image_within_pixel_limit(
            &[0xff, 0xd8, 0xff, 0xe0, 0x00, 0x00],
            "image/jpeg"
        ));
        assert!(!image_within_pixel_limit(
            &[0xff, 0xd8, 0xff, 0xe0, 0xff, 0xff],
            "image/jpeg"
        ));
        // SOF segment shorter than its fixed fields.
        assert!(!image_within_pixel_limit(
            &[0xff, 0xd8, 0xff, 0xc0, 0x00, 0x04, 8, 0, 16, 0, 16],
            "image/jpeg"
        ));
        // Truncated inside the SOF header.
        let sof = jpeg_with_sof(16, 16);
        assert!(!image_within_pixel_limit(&sof[..25], "image/jpeg"));
        assert!(!image_within_pixel_limit(&[0xff, 0xd8], "image/jpeg"));
        assert!(!image_within_pixel_limit(&[0xff, 0xd8, 0xff], "image/jpeg"));
    }

    #[test]
    fn webp_vp8_lossy_is_bounded() {
        assert!(image_within_pixel_limit(&webp_vp8(16, 16), "image/webp"));
        assert!(!image_within_pixel_limit(
            &webp_vp8(16_383, 16_383),
            "image/webp"
        ));
        let mut bad_start = webp_vp8(16, 16);
        bad_start[23] = 0x00;
        assert!(!image_within_pixel_limit(&bad_start, "image/webp"));
        let short = webp_vp8(16, 16);
        assert!(!image_within_pixel_limit(&short[..24], "image/webp"));
    }

    #[test]
    fn webp_vp8l_lossless_is_bounded() {
        assert!(image_within_pixel_limit(&webp_vp8l(16, 16), "image/webp"));
        assert!(!image_within_pixel_limit(
            &webp_vp8l(16_384, 16_384),
            "image/webp"
        ));
        let mut bad_signature = webp_vp8l(16, 16);
        bad_signature[20] = 0x00;
        assert!(!image_within_pixel_limit(&bad_signature, "image/webp"));
        let short = webp_vp8l(16, 16);
        assert!(!image_within_pixel_limit(&short[..21], "image/webp"));
    }

    #[test]
    fn webp_vp8x_extended_canvas_is_bounded() {
        assert!(image_within_pixel_limit(&webp_vp8x(100, 100), "image/webp"));
        assert!(!image_within_pixel_limit(
            &webp_vp8x(1 << 24, 1),
            "image/webp"
        ));
        assert!(!image_within_pixel_limit(
            &webp_vp8x(1 << 24, 1 << 24),
            "image/webp"
        ));
        let short = webp_vp8x(100, 100);
        assert!(!image_within_pixel_limit(&short[..26], "image/webp"));
    }

    #[test]
    fn webp_unknown_chunks_and_truncated_riff_are_rejected() {
        assert!(!image_within_pixel_limit(
            &webp_chunk(b"ALPH", &[0; 10]),
            "image/webp"
        ));
        assert!(!image_within_pixel_limit(
            &webp_chunk(b"XYZW", &[0; 10]),
            "image/webp"
        ));
        assert!(!image_within_pixel_limit(
            b"RIFF\x04\0\0\0WEBP",
            "image/webp"
        ));
        assert!(!image_within_pixel_limit(b"RIFF", "image/webp"));
    }

    #[test]
    fn dimension_check_requires_matching_mime_and_known_type() {
        assert!(!image_within_pixel_limit(&png_header(16, 16), "image/jpeg"));
        assert!(!image_within_pixel_limit(&png_header(16, 16), "image/bmp"));
        assert!(!image_within_pixel_limit(&gif_header(16, 16), "image/png"));
    }

    #[test]
    fn image_pixel_count_obeys_the_remaining_operation_budget() {
        let image = png_header(100, 100);
        assert_eq!(image_pixel_count(&image, "image/png", 10_000), Some(10_000));
        assert_eq!(image_pixel_count(&image, "image/png", 9_999), None);
        assert_eq!(image_pixel_count(&image, "image/jpeg", 10_000), None);
    }

    #[test]
    fn remote_image_budgets_are_capped_and_reject_zero_or_overflow() {
        assert_eq!(
            remote_image_budget(usize::MAX, u64::MAX),
            Ok((MAX_REMOTE_IMAGE_BYTES, MAX_IMAGE_PIXELS))
        );
        assert!(remote_image_budget(0, 1).is_err());
        assert!(remote_image_chunk_size(usize::MAX, 1, MAX_REMOTE_IMAGE_BYTES).is_none());
        assert_eq!(remote_image_chunk_size(7, 3, 10), Some(10));
        assert_eq!(remote_image_chunk_size(7, 4, 10), None);
    }

    #[tokio::test]
    async fn protection_toggles_skip_list_checks_but_keep_ssrf_rules() {
        let tracker = validate_public_url_with_resolver(
            "https://images.example.test/email/track/pixel.gif",
            None,
            ProtectionPolicy {
                block_advertising_and_tracking: false,
                block_reported_threats: true,
            },
            |host, port| async move {
                assert_eq!(host, "images.example.test");
                assert_eq!(port, 443);
                Ok(vec!["8.8.8.8:443".parse().unwrap()])
            },
        )
        .await
        .unwrap();
        assert!(matches!(tracker, PublicImageTarget::Fetch(_, _, _)));

        let domain = crate::threat_blocking::test_listed_domain();
        let url = format!("https://{domain}/family/photo.jpg");
        let reported = validate_public_url_with_resolver(
            &url,
            None,
            ProtectionPolicy {
                block_advertising_and_tracking: true,
                block_reported_threats: false,
            },
            |host, port| async move {
                assert_eq!(host, domain);
                assert_eq!(port, 443);
                Ok(vec!["8.8.8.8:443".parse().unwrap()])
            },
        )
        .await
        .unwrap();
        assert!(matches!(reported, PublicImageTarget::Fetch(_, _, _)));

        assert!(validate_public_url_with_resolver(
            "https://localhost/photo.jpg",
            None,
            ProtectionPolicy {
                block_advertising_and_tracking: false,
                block_reported_threats: false,
            },
            |_, _| async { panic!("Private-network images must never resolve DNS") },
        )
        .await
        .is_err());

        for url in [
            "https://localhost./photo.jpg",
            "https://sub.localhost./photo.jpg",
        ] {
            assert!(validate_public_url_with_resolver(
                url,
                None,
                ProtectionPolicy {
                    block_advertising_and_tracking: false,
                    block_reported_threats: false,
                },
                |_, _| async { panic!("Trailing-dot localhost images must never resolve DNS") },
            )
            .await
            .is_err());
        }

        for url in [
            "https://localhost./autoconfig.xml",
            "https://mail.localhost./settings.json",
        ] {
            assert!(validate_public_https_url_with_resolver(url, |_, _| async {
                panic!("Trailing-dot localhost settings must never resolve DNS")
            })
            .await
            .is_err());
        }
    }

    #[test]
    fn remote_image_results_are_typed_and_redacted() {
        assert_eq!(
            serde_json::to_value(RemoteImageResult::Blocked).unwrap(),
            serde_json::json!({"status": "blocked"})
        );
        assert_eq!(
            serde_json::to_value(RemoteImageResult::Loaded {
                data_url: "data:image/png;base64,".into(),
                byte_count: 4,
                pixel_count: 9,
            })
            .unwrap(),
            serde_json::json!({
                "status": "loaded",
                "dataUrl": "data:image/png;base64,",
                "byteCount": 4,
                "pixelCount": 9
            })
        );
        assert_eq!(
            serde_json::to_value(RemoteImageResult::ReportedThreat).unwrap(),
            serde_json::json!({"status": "reportedThreat"})
        );
        assert_eq!(
            serde_json::to_value(ExternalLinkCheck {
                url: "https://library.example.test/hours".into(),
                hostname: "library.example.test".into(),
                reported_threat: false,
            })
            .unwrap(),
            serde_json::json!({
                "url": "https://library.example.test/hours",
                "hostname": "library.example.test",
                "reportedThreat": false
            })
        );
    }

    #[test]
    fn blocks_non_public_addresses() {
        assert!(!is_public_ip("127.0.0.1".parse().unwrap()));
        assert!(!is_public_ip("169.254.1.2".parse().unwrap()));
        assert!(!is_public_ip("10.2.3.4".parse().unwrap()));
        assert!(!is_public_ip("::1".parse().unwrap()));
        assert!(!is_public_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_public_ip("::ffff:10.0.0.1".parse().unwrap()));
        assert!(!is_public_ip("::ffff:169.254.169.254".parse().unwrap()));
        assert!(!is_public_ip("2001:db8::1".parse().unwrap()));
        assert!(!is_public_ip("192.0.2.1".parse().unwrap()));
        assert!(!is_public_ip("198.51.100.1".parse().unwrap()));
        assert!(!is_public_ip("203.0.113.1".parse().unwrap()));
        assert!(!is_public_ip("64:ff9b::192.0.2.1".parse().unwrap()));
        assert!(!is_public_ip("2002:c000:201::1".parse().unwrap()));
        assert!(!is_public_ip(
            "2001:0:4136:e378:8000:63bf:3fff:fdd2".parse().unwrap()
        ));
        assert!(is_public_ip("1.1.1.1".parse().unwrap()));
        assert!(is_public_ip("2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn removes_path_components_from_names() {
        assert_eq!(safe_filename("../../secret.txt"), "secret.txt");
        assert_eq!(safe_filename("a/b\\c.txt"), "abc.txt");
        assert_eq!(
            safe_filename("bad<file>name:\"test\"|?.pdf"),
            "badfilenametest.pdf"
        );
        assert_eq!(safe_filename("CON"), "attachment_CON");
        assert_eq!(safe_filename("nul.txt"), "attachment_nul.txt");
        assert_eq!(safe_filename("AUX.tar.gz"), "attachment_AUX.tar.gz");
        assert_eq!(safe_filename("com1.txt"), "attachment_com1.txt");
        assert_eq!(safe_filename("lpt1.pdf"), "attachment_lpt1.pdf");
    }

    #[test]
    fn errors_are_redacted() {
        let secret = "person@example.com password=hunter2";
        let message = redact_error(&secret, "Connection");
        assert!(!message.contains("person"));
        assert!(!message.contains("hunter2"));
    }

    #[test]
    fn image_content_type_accepts_browser_variants_and_rejects_svg_or_html() {
        assert!(is_allowed_image_content_type("image/png"));
        assert!(is_allowed_image_content_type("image/jpg"));
        assert!(is_allowed_image_content_type("image/pjpeg"));
        assert!(is_allowed_image_content_type("application/octet-stream"));
        assert!(!is_allowed_image_content_type("image/svg+xml"));
        assert!(!is_allowed_image_content_type("text/html"));
        assert!(!is_allowed_image_content_type("application/javascript"));
    }
}
