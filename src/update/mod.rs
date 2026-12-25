//! On-demand manual GitHub Release update checker and verified self-updater.
//! Never makes background network requests; only runs when the user explicitly clicks
//! "检查更新" in the Settings dialog.

mod http;
mod install;
mod release;
mod script;

pub use install::{
    can_self_update, prepare_self_update, signal_update_ready, spawn_updater_helper, PreparedUpdate,
};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

pub(super) const GITHUB_WEB_HOST: &str = "github.com";
const GITHUB_WEB_LATEST_PATH: &str = "/Reeeabc/MiKVM/releases/latest";
const GITHUB_WEB_ATOM_PATH: &str = "/Reeeabc/MiKVM/releases.atom";
const GITHUB_API_HOST: &str = "api.github.com";
const GITHUB_API_LATEST_PATH: &str = "/repos/Reeeabc/MiKVM/releases/latest";
pub(super) const FALLBACK_RELEASE_URL: &str = "https://github.com/Reeeabc/MiKVM/releases/latest";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckResult {
    UpToDate {
        latest: String,
    },
    UpdateAvailable {
        latest: String,
        url: String,
        notes: Option<String>,
    },
    Error(String),
}

/// Primary method: probe `https://github.com/Reeeabc/MiKVM/releases/latest` without following
/// redirects and extract the latest tag from the HTTP 302 `Location` header.
/// This bypasses `api.github.com` anonymous IP rate limits (60 req/hr) that often trigger HTTP 403
/// on shared proxy exit nodes.
fn fetch_latest_via_web_redirect() -> Result<(String, String), String> {
    let location = http::fetch_redirect_location(GITHUB_WEB_HOST, GITHUB_WEB_LATEST_PATH)?;
    release::extract_tag_from_redirect_url(&location)
        .ok_or_else(|| "未能从发布页地址解析版本号".to_string())
}

fn fetch_release_notes_via_atom(tag: &str) -> Option<String> {
    match http::fetch_https_get(
        GITHUB_WEB_HOST,
        GITHUB_WEB_ATOM_PATH,
        Some("application/atom+xml"),
    ) {
        Ok(xml) => release::extract_notes_from_atom(&xml, tag),
        Err(e) => {
            diag_log!("UPD", "atom notes fetch skipped: {}", e);
            None
        }
    }
}

pub fn check_latest_release() -> UpdateCheckResult {
    let mut preloaded_notes: Option<String> = None;
    let resolved = match fetch_latest_via_web_redirect() {
        Ok(pair) => Ok(pair),
        Err(web_err) => {
            diag_log!(
                "UPD",
                "web redirect probe failed ({}), trying API fallback",
                web_err
            );
            http::fetch_https_get(
                GITHUB_API_HOST,
                GITHUB_API_LATEST_PATH,
                Some("application/vnd.github+json"),
            )
            .and_then(|body| {
                let tag = release::extract_json_string(&body, "tag_name")
                    .ok_or_else(|| "解析版本信息失败".to_string())?;
                let url = release::extract_json_string(&body, "html_url")
                    .filter(|u| u.starts_with("https://github.com/"))
                    .unwrap_or_else(|| FALLBACK_RELEASE_URL.to_string());
                if let Some(md) = release::extract_json_string(&body, "body") {
                    preloaded_notes = release::format_notes_summary(&md);
                }
                Ok((tag, url))
            })
        }
    };

    let (tag, url) = match resolved {
        Ok(pair) => pair,
        Err(e) => {
            diag_log!("UPD", "check failed: {}", e);
            return UpdateCheckResult::Error(e);
        }
    };
    if release::is_newer_version(CURRENT_VERSION, &tag) {
        let notes = preloaded_notes.or_else(|| fetch_release_notes_via_atom(&tag));
        diag_log!(
            "UPD",
            "update available: current=v{} latest={} has_notes={}",
            CURRENT_VERSION,
            tag,
            notes.is_some()
        );
        UpdateCheckResult::UpdateAvailable {
            latest: tag,
            url,
            notes,
        }
    } else {
        diag_log!(
            "UPD",
            "up to date: current=v{} latest={}",
            CURRENT_VERSION,
            tag
        );
        UpdateCheckResult::UpToDate { latest: tag }
    }
}
