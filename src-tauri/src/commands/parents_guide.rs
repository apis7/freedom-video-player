//! IMDb Parents Guide fetcher.
//!
//! IMDb answers plain HTTP requests for this page with a bot-check
//! (HTTP 202, empty body) that only a real browser engine passes. So we
//! open a HIDDEN webview window on the page, let WebView2 clear the check
//! like any browser, and run a small script in the page that:
//!   1. waits for the page's embedded `__NEXT_DATA__` JSON (severity votes),
//!   2. clicks every "See all N" button so all items are in the DOM,
//!   3. collects each category's item texts,
//!   4. hands the result back by navigating to a sentinel URL
//!      (`https://fvp-result.invalid/?d=<base64url json>`) which our
//!      `on_navigation` hook intercepts and cancels.
//!
//! No IPC is exposed to imdb.com — the sentinel navigation is the only
//! channel, and only this window has the hook. Results are cached per
//! title under app-local-data/parents-guide/<tt-id>.json.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;
use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

const SENTINEL_HOST: &str = "fvp-result.invalid";
/// Second (final) attempt — the bot-check cookie is usually set by now.
const FETCH_TIMEOUT: Duration = Duration::from_secs(40);
/// First attempt — long enough for a normal load + bot check, short
/// enough that the automatic retry happens before the user gives up.
const FIRST_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(25);
const CACHE_MAX_AGE_SECS: i64 = 30 * 24 * 3600;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PgItem {
    pub text: String,
    #[serde(default)]
    pub spoiler: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PgCategory {
    /// "nudity" | "violence" | "profanity" | "alcohol" | "frightening"
    pub id: String,
    pub name: String,
    /// "None" | "Mild" | "Moderate" | "Severe" (winning vote), if any votes.
    pub severity: Option<String>,
    #[serde(default)]
    pub severity_votes: u32,
    #[serde(default)]
    pub total_votes: u32,
    /// How many items IMDb says exist (to detect incomplete scrapes).
    #[serde(default)]
    pub expected_items: u32,
    pub items: Vec<PgItem>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ParentsGuide {
    pub imdb_id: String,
    pub title: String,
    pub url: String,
    pub fetched_at: i64,
    pub categories: Vec<PgCategory>,
}

/// Script injected into the hidden window (runs on every page load there).
const SCRAPER_JS: &str = r#"
(function () {
  if (!/\/parentalguide/.test(location.pathname)) return;
  if (window.__fvpPgRunning) return;
  window.__fvpPgRunning = true;
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const send = (obj) => {
    const bytes = new TextEncoder().encode(JSON.stringify(obj));
    let bin = "";
    for (let i = 0; i < bytes.length; i++) bin += String.fromCharCode(bytes[i]);
    const b64 = btoa(bin).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
    location.href = "https://fvp-result.invalid/?d=" + b64;
  };
  const MAP = { nudity: "NUDITY", violence: "VIOLENCE", profanity: "PROFANITY",
                alcohol: "ALCOHOL", frightening: "FRIGHTENING" };
  async function run() {
    const t0 = Date.now();
    let nd = null;
    while (Date.now() - t0 < 30000) {
      const el = document.getElementById("__NEXT_DATA__");
      if (el) { try { nd = JSON.parse(el.textContent); } catch (e) {} }
      if (nd && document.querySelector('[data-testid^="sub-section-"]')) break;
      await sleep(300);
    }
    if (!nd) return; // bot-check page — it reloads itself and we run again
    const title = nd?.props?.pageProps?.contentData?.data?.title || {};
    const pg = title.parentsGuide || {};
    const summary = {};
    for (const c of pg.categories || []) {
      summary[c?.category?.id] = {
        name: c?.category?.text || "",
        severity: c?.severity?.text || null,
        severity_votes: c?.severity?.votedFor || 0,
        total_votes: c?.totalSeverityVotes || 0,
      };
    }
    const expected = {};
    for (const group of [pg.nonSpoilerCategories || [], pg.spoilerCategories || []]) {
      for (const c of group) {
        const id = c?.category?.id;
        expected[id] = (expected[id] || 0) + (c?.guideItems?.total || 0);
      }
    }
    const spoilerTexts = new Set();
    for (const c of pg.spoilerCategories || [])
      for (const e of c?.guideItems?.edges || [])
        if (e?.node?.text?.plaidHtml) spoilerTexts.add(e.node.text.plaidHtml);

    // Expand everything: "See all N" plus any spoiler reveal buttons.
    for (let pass = 0; pass < 4; pass++) {
      let clicked = 0;
      document.querySelectorAll("button, a[role=button], span[role=button]").forEach((b) => {
        const t = (b.textContent || "").trim();
        if ((/^see all\b/i.test(t) || /spoiler/i.test(t)) && !b.dataset.fvpClicked) {
          b.dataset.fvpClicked = "1"; b.click(); clicked++;
        }
      });
      await sleep(clicked ? 1800 : 400);
    }
    const toText = (el) => (el.innerText || el.textContent || "").replace(/\s+/g, " ").trim();
    const categories = [];
    for (const [key, id] of Object.entries(MAP)) {
      const sec = document.querySelector('[data-testid="sub-section-' + key + '"]');
      const seen = new Set();
      const items = [];
      if (sec) {
        sec.querySelectorAll(".ipc-html-content-inner-div").forEach((d) => {
          const t = toText(d);
          if (t && !seen.has(t)) { seen.add(t); items.push({ text: t, spoiler: spoilerTexts.has(t) }); }
        });
      }
      const s = summary[id] || {};
      categories.push({
        id: key, name: s.name || key, severity: s.severity || null,
        severity_votes: s.severity_votes || 0, total_votes: s.total_votes || 0,
        expected_items: expected[id] || 0, items,
      });
    }
    send({ ok: true, title: (title.titleText && title.titleText.text) || document.title,
           url: location.href, categories });
  }
  run().catch((e) => send({ ok: false, error: String(e) }));
})();
"#;

#[derive(Deserialize)]
struct ScrapePayload {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    categories: Vec<PgCategory>,
}

fn valid_imdb_id(id: &str) -> bool {
    id.len() >= 7
        && id.len() <= 12
        && id.starts_with("tt")
        && id[2..].chars().all(|c| c.is_ascii_digit())
}

fn cache_path(app: &tauri::AppHandle, imdb_id: &str) -> Option<PathBuf> {
    let dir = app.path().app_local_data_dir().ok()?.join("parents-guide");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir.join(format!("{imdb_id}.json")))
}

fn decode_b64url(s: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s).ok()
}

/// Make the scraper window impossible to see or click, while Windows still
/// treats it as a shown window (hidden webviews get throttled and IMDb's
/// bot-check never finishes): parked outside every monitor via SetWindowPos,
/// click-through, never activates, no taskbar/Alt-Tab entry. (A transparent
/// layered window doesn't work — WebView2 ignores layered alpha.)
fn make_invisible(window: &tauri::WebviewWindow) {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, SetWindowLongPtrW, SetWindowPos,
            GWL_EXSTYLE, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_NOACTIVATE, SWP_NOSIZE,
            SWP_NOZORDER, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
        };
        if let Ok(h) = window.hwnd() {
            let hwnd = h.0 as windows_sys::Win32::Foundation::HWND;
            unsafe {
                // No taskbar / Alt-Tab entry, never activates, click-through.
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let add = (WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW) as isize;
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | add);
                // Park it fully outside the whole virtual desktop (all
                // monitors), measured in physical pixels. The builder's
                // `position` isn't reliably honoured, so do it directly.
                let mut r: RECT = std::mem::zeroed();
                GetWindowRect(hwnd, &mut r);
                let w = (r.right - r.left).max(1);
                let h_px = (r.bottom - r.top).max(1);
                let x = GetSystemMetrics(SM_XVIRTUALSCREEN) - w - 200;
                let y = GetSystemMetrics(SM_YVIRTUALSCREEN) - h_px - 200;
                SetWindowPos(hwnd, std::ptr::null_mut(), x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = window;
}

/// Log where the scraper window really is (verifies it's off-screen).
fn log_window_rect(window: &tauri::WebviewWindow, when: &str) {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowRect;
        if let Ok(h) = window.hwnd() {
            let mut r: RECT = unsafe { std::mem::zeroed() };
            unsafe { GetWindowRect(h.0 as windows_sys::Win32::Foundation::HWND, &mut r) };
            crate::log!("parents-guide", "  window rect {when}: ({},{})-({},{})", r.left, r.top, r.right, r.bottom);
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (window, when);
}

/// One scrape attempt in a fresh window. Returns the encoded payload.
///
/// The window is VISIBLE but parked far off-screen, never activated and not
/// in the taskbar: Windows throttles hidden webviews (timers, rendering),
/// which made IMDb's JS bot-check crawl past our timeout.
async fn scrape_once(
    app: &tauri::AppHandle,
    url: &str,
    attempt: u32,
    timeout: Duration,
) -> Result<String, String> {
    let parsed: tauri::Url = url.parse().map_err(|e| format!("url: {e}"))?;
    let (tx, rx) = mpsc::channel::<String>();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let label = format!("pg-scraper-{nanos}-{attempt}");
    crate::log!("parents-guide", "fetching {url} (attempt {attempt}, off-screen window {label})");
    let navs = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let navs_cb = navs.clone();

    let window = WebviewWindowBuilder::new(app, &label, WebviewUrl::External(parsed))
        .title("FVP — fetching parents guide")
        // Built hidden, parked outside every monitor + click-through, THEN
        // shown (see make_invisible) — so it never appears on screen.
        .visible(false)
        .focused(false)
        .decorations(false)
        .skip_taskbar(true)
        .position(-20000.0, -20000.0)
        .inner_size(1200.0, 900.0)
        .initialization_script(SCRAPER_JS)
        .on_navigation(move |u| {
            if u.host_str() == Some(SENTINEL_HOST) {
                if let Some((_, d)) = u.query_pairs().find(|(k, _)| k == "d") {
                    let _ = tx.send(d.into_owned());
                }
                return false; // cancel — never actually leave the page
            }
            let n = navs_cb.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n <= 6 {
                crate::log!(
                    "parents-guide",
                    "  page load #{n}: {}{}",
                    u.host_str().unwrap_or("?"),
                    u.path()
                );
            }
            // Only let this window wander around imdb.com — plus Amazon's
            // sign-in check, which IMDb bounces through and back. Blocking
            // that redirect left the page stuck until the timeout.
            matches!(u.host_str(), Some(h)
                if h == "imdb.com" || h.ends_with(".imdb.com")
                || h == "amazon.com" || h.ends_with(".amazon.com"))
        })
        .build()
        .map_err(|e| format!("open window: {e}"))?;
    make_invisible(&window);
    let _ = window.show();
    // Showing can move it back on-screen — re-park and verify.
    make_invisible(&window);
    log_window_rect(&window, "after show");

    let t0 = std::time::Instant::now();
    let got = tauri::async_runtime::spawn_blocking(move || rx.recv_timeout(timeout))
        .await
        .map_err(|e| format!("wait task: {e}"))?;
    let _ = window.close();
    match got {
        Ok(e) => {
            crate::log!(
                "parents-guide",
                "  got the page in {:.1} s after {} page load(s)",
                t0.elapsed().as_secs_f64(),
                navs.load(std::sync::atomic::Ordering::Relaxed)
            );
            Ok(e)
        }
        Err(_) => Err(format!(
            "no result within {} s ({} page load(s) — {})",
            timeout.as_secs(),
            navs.load(std::sync::atomic::Ordering::Relaxed),
            if navs.load(std::sync::atomic::Ordering::Relaxed) >= 2 {
                "bot check probably still running"
            } else {
                "page never finished loading"
            }
        )),
    }
}

/// Fetch (or load from cache) the IMDb Parents Guide for a title.
#[tauri::command]
pub async fn parents_guide_fetch(
    app: tauri::AppHandle,
    imdb_id: String,
    force: Option<bool>,
    // Return the cached copy (any age) or an error — never open a window.
    cache_only: Option<bool>,
) -> Result<ParentsGuide, String> {
    if !valid_imdb_id(&imdb_id) {
        return Err(format!("not an IMDb title id: {imdb_id:?}"));
    }
    let now = chrono::Utc::now().timestamp();
    let cache = cache_path(&app, &imdb_id);
    if !force.unwrap_or(false) {
        if let Some(p) = &cache {
            if let Ok(s) = std::fs::read_to_string(p) {
                if let Ok(g) = serde_json::from_str::<ParentsGuide>(&s) {
                    if cache_only.unwrap_or(false) || now - g.fetched_at < CACHE_MAX_AGE_SECS {
                        return Ok(g);
                    }
                }
            }
        }
    }
    if cache_only.unwrap_or(false) {
        return Err("not cached".into());
    }

    let url = format!("https://www.imdb.com/title/{imdb_id}/parentalguide/");
    // IMDb's bot check: on a fresh visit (or once its cookie expires) the
    // first load is a JS challenge that must finish before the real page
    // appears. The pass is stored as a cookie, so a SECOND attempt sails
    // through in ~4 s. Old behaviour: one 60 s attempt in a hidden window
    // (Windows throttles hidden webviews, so the challenge often didn't
    // finish) → "timed out", yet reopening worked. Now: an un-throttled
    // off-screen window, and an automatic second attempt.
    let mut encoded = None;
    for attempt in 1..=2u32 {
        let timeout = if attempt == 1 { FIRST_ATTEMPT_TIMEOUT } else { FETCH_TIMEOUT };
        match scrape_once(&app, &url, attempt, timeout).await {
            Ok(e) => {
                encoded = Some(e);
                break;
            }
            Err(e) => {
                crate::log!("parents-guide", "{imdb_id}: attempt {attempt} failed: {e}");
            }
        }
    }
    let encoded = encoded.ok_or_else(|| {
        "Couldn't load IMDb's parents guide after 2 tries (no internet, IMDb is blocking \
         automated access right now, or its page layout changed). Try Refresh in a minute."
            .to_string()
    })?;
    if encoded.len() > 4_000_000 {
        return Err("parents guide payload too large".into());
    }
    let bytes = decode_b64url(&encoded).ok_or("bad payload encoding")?;
    let payload: ScrapePayload =
        serde_json::from_slice(&bytes).map_err(|e| format!("bad payload: {e}"))?;
    if !payload.ok {
        return Err(format!(
            "IMDb page script failed: {}",
            payload.error.unwrap_or_default()
        ));
    }
    let mut categories = payload.categories;
    for c in &mut categories {
        c.items.truncate(500);
        for it in &mut c.items {
            it.text.truncate(4000);
        }
    }
    let total: usize = categories.iter().map(|c| c.items.len()).sum();
    crate::log!(
        "parents-guide",
        "{imdb_id}: {} categories, {total} items ({})",
        categories.len(),
        payload.title
    );
    let guide = ParentsGuide {
        imdb_id: imdb_id.clone(),
        title: payload.title,
        url: if payload.url.is_empty() { url } else { payload.url },
        fetched_at: now,
        categories,
    };
    if let Some(p) = cache {
        if let Ok(s) = serde_json::to_string(&guide) {
            let _ = std::fs::write(p, s);
        }
    }
    Ok(guide)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn imdb_ids() {
        assert!(valid_imdb_id("tt0983193"));
        assert!(valid_imdb_id("tt10872600"));
        assert!(!valid_imdb_id("tt"));
        assert!(!valid_imdb_id("nm0000123"));
        assert!(!valid_imdb_id("tt09/../x"));
    }
}
