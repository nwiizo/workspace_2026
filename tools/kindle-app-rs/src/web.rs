mod position;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use chromiumoxide::browser::Browser;
use chromiumoxide::keys;
use chromiumoxide::page::Page;
use chromiumoxide_cdp::cdp::browser_protocol::input::{
    DispatchKeyEventParams, DispatchKeyEventType, DispatchMouseEventParams, DispatchMouseEventType,
    MouseButton,
};
use chromiumoxide_cdp::cdp::browser_protocol::page::{
    CaptureScreenshotFormat, CaptureScreenshotParams,
};
use chromiumoxide_cdp::cdp::browser_protocol::target::CreateTargetParams;
use chrono::Local;
use clap::ValueEnum;
use futures::StreamExt;
use serde::Deserialize;
use tokio::time::{Instant, sleep};

use crate::metadata::{LocationMetadata, WebMetadata, WebPageMetadata, write_json_atomic};
use position::{PositionSource, Reader, initial_reader_state};

const DEFAULT_CHROME: &str = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
pub const DEFAULT_DEBUG_PORT: u16 = 9445;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    Single,
    Double,
    Default,
}

impl Layout {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Double => "double",
            Self::Default => "default",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum WaitStrategy {
    Hybrid,
    #[value(name = "location_change")]
    LocationChange,
    Fixed,
}

#[derive(Clone, Debug)]
pub struct WebCaptureOptions {
    pub asin: String,
    pub layout: Layout,
    pub output: PathBuf,
    pub start: Option<i64>,
    pub end: Option<i64>,
    pub headless: bool,
    pub max_pages: Option<usize>,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub chrome_profile: PathBuf,
    pub chrome_path: Option<PathBuf>,
    pub debug_port: u16,
    pub wait_strategy: WaitStrategy,
    pub wait_timeout: f64,
    pub browser_timeout_ms: u64,
    pub wait_for_login: bool,
    pub login_timeout_ms: u64,
    pub overwrite: bool,
}

#[derive(Clone, Copy, Debug)]
struct NavigationKeys {
    forward: &'static str,
    backward: &'static str,
}

const NEXT_BUTTON: &str = r#"button[aria-label="次のページ"],button[aria-label="Next page" i]"#;
const PREVIOUS_BUTTON: &str =
    r#"button[aria-label="前のページ"],button[aria-label="Previous page" i]"#;

#[derive(Clone, Copy)]
enum Navigation {
    Renderer,
    Buttons,
    Keys(NavigationKeys),
}

impl Navigation {
    async fn turn(self, page: &Page, forward: bool) -> Result<()> {
        match self {
            Self::Renderer => {
                page.evaluate("KindleRenderer.nextScreen()")
                    .await
                    .context("failed to advance Kindle Web Reader")?;
            }
            Self::Buttons => {
                let selector = if forward {
                    NEXT_BUTTON
                } else {
                    PREVIOUS_BUTTON
                };
                // The Reader replaces its buttons during pagination. Resolve the current
                // screen coordinates without holding a DOM node across protocol calls.
                let script = format!(
                    r#"(() => {{
                    const rect = document.querySelector('{}')?.getBoundingClientRect();
                    return rect?.width && rect.height
                        ? [rect.x + rect.width / 2, rect.y + rect.height / 2] : [];
                }})()"#,
                    selector
                );
                let point = page.evaluate(script).await?.into_value::<Vec<f64>>()?;
                if let &[x, y] = point.as_slice() {
                    for kind in [
                        DispatchMouseEventType::MousePressed,
                        DispatchMouseEventType::MouseReleased,
                    ] {
                        let event = DispatchMouseEventParams::builder()
                            .r#type(kind)
                            .x(x)
                            .y(y)
                            .button(MouseButton::Left)
                            .click_count(1)
                            .build()
                            .map_err(anyhow::Error::msg)?;
                        page.execute(event)
                            .await
                            .context("failed to click the Kindle page-turn button")?;
                    }
                }
            }
            Self::Keys(keys) => {
                press_page_key(page, if forward { keys.forward } else { keys.backward }).await?;
            }
        }
        Ok(())
    }

    /// Reports whether a page-turn button remains in this direction. Only button
    /// navigation can tell; the other methods return `None`.
    async fn has_button(self, page: &Page, forward: bool) -> Option<bool> {
        let Self::Buttons = self else {
            return None;
        };
        let selector = if forward {
            NEXT_BUTTON
        } else {
            PREVIOUS_BUTTON
        };
        Some(page.find_element(selector).await.is_ok())
    }
}

pub fn validate_asin(asin: &str) -> Result<String> {
    let asin = asin.trim().to_ascii_uppercase();
    ensure!(
        asin.len() == 10 && asin.bytes().all(|byte| byte.is_ascii_alphanumeric()),
        "ASIN must contain exactly 10 ASCII letters or digits"
    );
    Ok(asin)
}

pub fn reader_url(asin: &str) -> Result<String> {
    Ok(format!(
        "https://read.amazon.co.jp/?asin={}",
        validate_asin(asin)?
    ))
}

pub async fn capture_book(options: &WebCaptureOptions) -> Result<WebMetadata> {
    validate_options(options)?;
    if !options.overwrite {
        crate::capture_output::prepare(&options.output, false)?;
    }
    fs::create_dir_all(&options.chrome_profile).with_context(|| {
        format!(
            "failed to create dedicated Chrome profile: {}",
            options.chrome_profile.display()
        )
    })?;

    let chrome_path = options
        .chrome_path
        .as_deref()
        .unwrap_or_else(|| Path::new(DEFAULT_CHROME));
    ensure!(
        chrome_path.is_file(),
        "Chrome executable not found: {}; pass --chrome-path",
        chrome_path.display()
    );

    let url = reader_url(&options.asin)?;
    let (browser, mut handler) = connect_or_launch_chrome(chrome_path, &url, options).await?;
    let handler_task = tokio::spawn(async move {
        while let Some(message) = handler.next().await {
            if message.is_err() {
                break;
            }
        }
    });

    let result = capture_with_browser(&browser, options).await;
    handler_task.abort();

    result?;
    read_saved_metadata(options)
}

async fn connect_or_launch_chrome(
    chrome_path: &Path,
    url: &str,
    options: &WebCaptureOptions,
) -> Result<(Browser, chromiumoxide::handler::Handler)> {
    let endpoint = format!("http://127.0.0.1:{}", options.debug_port);
    if let Ok(connection) = Browser::connect(&endpoint).await {
        eprintln!(
            "connected to the existing Chrome session on port {}",
            options.debug_port
        );
        return Ok(connection);
    }

    let args = chrome_launch_args(
        &options.chrome_profile,
        options.debug_port,
        url,
        options.viewport_width,
        options.viewport_height,
        options.headless,
    );
    chrome_launch_command(chrome_path, &args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to start normal Chrome: {}", chrome_path.display()))?;

    let deadline = Instant::now() + Duration::from_millis(options.browser_timeout_ms);
    while Instant::now() < deadline {
        if let Ok(connection) = Browser::connect(&endpoint).await {
            eprintln!(
                "started a user-driven Chrome session on port {}; the window will remain open",
                options.debug_port
            );
            return Ok(connection);
        }
        sleep(Duration::from_millis(250)).await;
    }
    bail!(
        "Chrome did not expose debug port {}; close any process using {} and retry",
        options.debug_port,
        options.chrome_profile.display()
    )
}

fn chrome_launch_args(
    profile: &Path,
    debug_port: u16,
    url: &str,
    viewport_width: u32,
    viewport_height: u32,
    headless: bool,
) -> Vec<String> {
    let mut args = vec![
        format!("--remote-debugging-port={debug_port}"),
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        format!("--window-size={viewport_width},{viewport_height}"),
    ];
    if headless {
        args.push("--headless=new".into());
    }
    args.push(url.into());
    args
}

fn chrome_launch_command(chrome_path: &Path, args: &[String]) -> Command {
    #[cfg(target_os = "macos")]
    if let Some(app_bundle) = chrome_path
        .ancestors()
        .find(|path| path.extension().is_some_and(|extension| extension == "app"))
    {
        let mut command = Command::new("/usr/bin/open");
        command.arg("-na").arg(app_bundle).arg("--args").args(args);
        return command;
    }

    let mut command = Command::new(chrome_path);
    command.args(args);
    command
}

async fn capture_with_browser(browser: &Browser, options: &WebCaptureOptions) -> Result<()> {
    let url = reader_url(&options.asin)?;
    let page = browser
        .new_page(
            CreateTargetParams::builder()
                .url(url)
                .background(true)
                .build()
                .map_err(anyhow::Error::msg)?,
        )
        .await
        .context("failed to open a fresh Kindle Web Reader tab")?;
    let mut ready =
        wait_for_renderer(&page, Duration::from_millis(options.browser_timeout_ms)).await;
    if !ready && options.wait_for_login && !options.headless {
        eprintln!("Complete the Kindle sign-in in the newly opened tab; waiting for the reader...");
        ready = wait_for_renderer(&page, Duration::from_millis(options.login_timeout_ms)).await;
    }
    ensure!(
        ready,
        "Kindle Reader is unavailable; finish sign-in in the dedicated Chrome tab and retry"
    );

    dismiss_dialogs(&page).await;
    if options.layout != Layout::Default && !set_layout(&page, options.layout).await? {
        eprintln!(
            "warning: requested layout could not be selected; continuing with the current layout"
        );
    }
    let initial_state =
        initial_reader_state(&page, options.start.is_some() || options.end.is_some()).await?;
    let reader = Reader {
        page: &page,
        source: initial_state.source,
    };
    let minimum = initial_state
        .minimum
        .context("Kindle Reader did not report a minimum position")?;
    let maximum = initial_state
        .maximum
        .context("Kindle Reader did not report a maximum position")?;
    let use_private_api = reader.source == PositionSource::Renderer;
    render_frame(&page).await?;
    // The cover shows only the next button and the last screen only the previous one.
    // Key events do not reach the background tab, so either button selects buttons.
    let navigation = if use_private_api {
        Navigation::Renderer
    } else if page.find_element(NEXT_BUTTON).await.is_ok()
        || page.find_element(PREVIOUS_BUTTON).await.is_ok()
    {
        Navigation::Buttons
    } else {
        Navigation::Keys(detect_navigation_keys(&reader, options).await?)
    };
    let start = options.start.unwrap_or(minimum);
    let end = options.end.unwrap_or(maximum);
    ensure!(
        start >= minimum && start <= maximum,
        "start position is outside the book range {minimum}..={maximum}"
    );
    ensure!(
        end >= start && end <= maximum,
        "end position must be within {start}..={maximum}"
    );
    if options.overwrite {
        crate::capture_output::prepare(&options.output, true)?;
    }

    let actual_start = navigate_to_position(&reader, start, navigation, options).await?;
    ensure!(
        actual_start <= end,
        "the nearest readable position {actual_start} is after the requested end {end}"
    );

    let mut pages = Vec::new();
    loop {
        wait_for_spinner(&page, Duration::from_secs_f64(options.wait_timeout)).await;
        let state = reader.state().await?;
        if !pages.is_empty() && state.top.is_some_and(|top| top > end) {
            break;
        }
        let page_number = pages.len() + 1;
        let filename = format!("page_{page_number:04}.png");
        let destination = options.output.join(&filename);
        let temporary = options
            .output
            .join(crate::capture_output::pending_page_name(page_number));
        let bytes = capture_viewport(&page).await?;
        fs::write(&temporary, bytes)
            .with_context(|| format!("failed to write screenshot: {}", temporary.display()))?;
        fs::rename(&temporary, &destination)
            .with_context(|| format!("failed to finalize screenshot: {}", destination.display()))?;

        let current = state.progress().unwrap_or(0);
        let total = state.maximum.unwrap_or(maximum);
        let percent = if total > 0 {
            ((current as f64 / total as f64) * 100.0).floor() as i64
        } else {
            0
        };
        pages.push(WebPageMetadata {
            page: page_number,
            location: LocationMetadata {
                current,
                total,
                percent: u8::try_from(percent.clamp(0, 100))
                    .context("location percentage is outside the supported range")?,
            },
            timestamp: Local::now().to_rfc3339(),
        });
        eprintln!("captured page {page_number} (position {current}/{total})");

        if options
            .max_pages
            .is_some_and(|maximum| pages.len() >= maximum)
            || state.progress().is_some_and(|progress| progress >= end)
        {
            break;
        }
        if use_private_api && !state.has_next {
            break;
        }
        let previous = state.progress();
        let mut advanced = false;
        for _ in 0..3 {
            navigation.turn(&page, true).await?;
            if wait_after_navigation(&reader, previous, options).await? {
                advanced = true;
                break;
            }
        }
        if !advanced {
            eprintln!("Reader position did not advance after 3 attempts; stopping capture");
            break;
        }
        if pages.len() % 50 == 0 && !wait_for_renderer(&page, Duration::from_secs(2)).await {
            bail!("Kindle session expired during capture");
        }
    }

    let metadata = WebMetadata {
        asin: validate_asin(&options.asin)?,
        layout: options.layout.as_str().into(),
        total_pages: pages.len(),
        position_range: [minimum, maximum],
        capture_range: [actual_start, end],
        captured_at: Local::now().to_rfc3339(),
        pages,
    };
    write_json_atomic(&options.output.join("metadata.json"), &metadata)
}

/// The Reader tab stays in the background, where Chrome renders no frames. A surface
/// capture makes Chrome render one, so the Reader draws its controls and applies a
/// pending page turn.
async fn render_frame(page: &Page) -> Result<()> {
    capture_viewport(page).await.map(drop)
}

async fn capture_viewport(page: &Page) -> Result<Vec<u8>> {
    // Page::screenshot first activates the tab, interrupting typing in other windows.
    let params = CaptureScreenshotParams::builder()
        .format(CaptureScreenshotFormat::Png)
        .from_surface(true)
        .capture_beyond_viewport(false)
        .build();
    let response = match page.execute(params.clone()).await {
        Err(chromiumoxide::error::CdpError::Timeout) => page.execute(params).await,
        result => result,
    }
    .context("failed to capture the browser viewport")?;
    STANDARD
        .decode(&response.result.data)
        .context("invalid screenshot data from Chrome")
}

fn read_saved_metadata(options: &WebCaptureOptions) -> Result<WebMetadata> {
    let path = options.output.join("metadata.json");
    let bytes = fs::read(&path)
        .with_context(|| format!("failed to read completed metadata: {}", path.display()))?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("failed to parse completed metadata: {}", path.display()))
}

fn validate_options(options: &WebCaptureOptions) -> Result<()> {
    validate_asin(&options.asin)?;
    ensure!(
        options.viewport_width > 0 && options.viewport_height > 0,
        "viewport dimensions must be positive"
    );
    ensure!(
        options.wait_timeout.is_finite() && options.wait_timeout > 0.0,
        "wait timeout must be a positive finite number"
    );
    ensure!(
        options.browser_timeout_ms > 0,
        "browser timeout must be positive"
    );
    ensure!(
        options.login_timeout_ms > 0,
        "login timeout must be positive"
    );
    ensure!(
        options.debug_port > 0,
        "debug port must be greater than zero"
    );
    ensure!(
        options.max_pages.is_none_or(|maximum| maximum > 0),
        "max pages must be greater than zero"
    );
    ensure!(
        !looks_like_default_chrome_profile(&options.chrome_profile)?,
        "the normal Chrome profile cannot be automated safely; use a dedicated --chrome-profile"
    );
    Ok(())
}

fn looks_like_default_chrome_profile(path: &Path) -> Result<bool> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Ok(path.ends_with("Library/Application Support/Google/Chrome"));
    };
    let default = home.join("Library/Application Support/Google/Chrome");
    profile_is_default_or_nested(path, &default)
}

fn profile_is_default_or_nested(path: &Path, default: &Path) -> Result<bool> {
    let candidate = fs::canonicalize(path).or_else(|_| std::path::absolute(path))?;
    let default = fs::canonicalize(default).or_else(|_| std::path::absolute(default))?;
    let candidate = candidate.to_string_lossy().to_lowercase();
    let default = default.to_string_lossy().to_lowercase();
    Ok(candidate == default || candidate.starts_with(&format!("{default}/")))
}

async fn wait_for_renderer(page: &Page, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut last_error = None;
    while Instant::now() < deadline {
        if renderer_present(page).await {
            dismiss_dialogs(page).await;
        }
        match initial_reader_state(page, false).await {
            Ok(_) => return true,
            Err(error) => last_error = Some(error),
        }
        sleep(Duration::from_millis(500)).await;
    }
    if let Some(error) = last_error {
        eprintln!("Kindle Reader is not ready yet: {error:#}");
    }
    false
}

async fn renderer_present(page: &Page) -> bool {
    page.evaluate("typeof globalThis.KindleRenderer !== 'undefined'")
        .await
        .ok()
        .and_then(|result| result.into_value::<bool>().ok())
        .unwrap_or(false)
}

async fn detect_navigation_keys(
    reader: &Reader<'_>,
    options: &WebCaptureOptions,
) -> Result<NavigationKeys> {
    for (key, opposite) in [("ArrowRight", "ArrowLeft"), ("ArrowLeft", "ArrowRight")] {
        let before = reader
            .state()
            .await?
            .progress()
            .context("Kindle Reader did not report the current position")?;
        press_page_key(reader.page, key).await?;
        if let Some(after) = wait_for_change(reader, Some(before), options).await? {
            return if after > before {
                Ok(NavigationKeys {
                    forward: key,
                    backward: opposite,
                })
            } else {
                Ok(NavigationKeys {
                    forward: opposite,
                    backward: key,
                })
            };
        }
    }
    Ok(NavigationKeys {
        forward: "ArrowRight",
        backward: "ArrowLeft",
    })
}

async fn navigate_to_position(
    reader: &Reader<'_>,
    target: i64,
    navigation: Navigation,
    options: &WebCaptureOptions,
) -> Result<i64> {
    if reader.source == PositionSource::Renderer {
        let previous = reader.state().await?.progress();
        reader
            .page
            .evaluate(format!("KindleRenderer.gotoPosition({target})"))
            .await
            .context("failed to move to the requested start position")?;
        wait_after_navigation(reader, previous, options).await?;
        return reader
            .state()
            .await?
            .progress()
            .context("Kindle Reader did not report the selected start position");
    }

    for attempt in 0..10_000 {
        let current = reader
            .state()
            .await?
            .progress()
            .context("Kindle Reader did not report the current position")?;
        if current == target {
            return Ok(current);
        }
        let moving_forward = target > current;
        let mut moved = None;
        for _ in 0..3 {
            navigation.turn(reader.page, moving_forward).await?;
            render_frame(reader.page).await?;
            moved = wait_for_change(reader, Some(current), options).await?;
            if moved.is_some() {
                break;
            }
        }
        let Some(next) = moved else {
            // The first and last screens lack a button in that direction. A remaining
            // button means the Reader ignored the turns, and starting here would skip pages.
            ensure!(
                navigation.has_button(reader.page, moving_forward).await != Some(true),
                "Kindle Reader stayed at position {current} instead of moving toward {target}"
            );
            return Ok(current);
        };
        ensure!(
            (moving_forward && next > current) || (!moving_forward && next < current),
            "Kindle Reader moved in the unexpected direction ({current} -> {next})"
        );
        if (moving_forward && next >= target) || (!moving_forward && next <= target) {
            return Ok(next);
        }
        if attempt > 0 && attempt % 25 == 0 {
            eprintln!("moving to start position: {next} toward {target}");
        }
    }
    bail!("could not reach Kindle position {target} within 10000 page turns")
}

async fn wait_for_change(
    reader: &Reader<'_>,
    previous: Option<i64>,
    options: &WebCaptureOptions,
) -> Result<Option<i64>> {
    let deadline = Instant::now() + Duration::from_secs_f64(options.wait_timeout);
    while Instant::now() < deadline {
        if let Ok(state) = reader.state().await
            && let Some(current) = state.progress()
            && Some(current) != previous
        {
            sleep(Duration::from_millis(300)).await;
            if reader.state().await?.progress() == Some(current) {
                return Ok(Some(current));
            }
        }
        sleep(Duration::from_millis(100)).await;
    }
    Ok(None)
}

async fn press_page_key(page: &Page, key: &str) -> Result<()> {
    let definition =
        keys::get_key_definition(key).with_context(|| format!("unsupported browser key: {key}"))?;
    let event = |event_type| {
        DispatchKeyEventParams::builder()
            .r#type(event_type)
            .key(definition.key)
            .code(definition.code)
            .windows_virtual_key_code(definition.key_code)
            .native_virtual_key_code(definition.key_code)
            .build()
            .map_err(anyhow::Error::msg)
    };
    page.execute(event(DispatchKeyEventType::RawKeyDown)?)
        .await
        .context("failed to send browser key-down event")?;
    page.execute(event(DispatchKeyEventType::KeyUp)?)
        .await
        .context("failed to send browser key-up event")?;
    Ok(())
}

async fn wait_after_navigation(
    reader: &Reader<'_>,
    previous: Option<i64>,
    options: &WebCaptureOptions,
) -> Result<bool> {
    let timeout = Duration::from_secs_f64(options.wait_timeout);
    if options.wait_strategy == WaitStrategy::Fixed {
        sleep(timeout).await;
        return Ok(true);
    }
    if wait_for_change(reader, previous, options).await?.is_some() {
        return Ok(true);
    }
    if options.wait_strategy == WaitStrategy::Hybrid {
        sleep(Duration::from_millis(500)).await;
    }
    Ok(false)
}

async fn wait_for_spinner(page: &Page, timeout: Duration) {
    const SCRIPT: &str = r#"(() => {
const nodes = document.querySelectorAll('[role="progressbar"], [class*="loading"], [class*="spinner"]');
return [...nodes].every(node => {
  const style = getComputedStyle(node);
  return style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0';
});
})()"#;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let hidden = page
            .evaluate(SCRIPT)
            .await
            .ok()
            .and_then(|result| result.into_value::<bool>().ok())
            .unwrap_or(false);
        if hidden {
            return;
        }
        sleep(Duration::from_millis(100)).await;
    }
}

async fn dismiss_dialogs(page: &Page) {
    const SCRIPT: &str = r#"(() => {
const alert = document.querySelector('ion-alert[is-open="true"]');
if (alert) {
  const no = alert.buttons?.find(button => ['No', 'いいえ'].includes(button.text)) ?? alert.buttons?.[0];
  try { no?.handler?.(); } catch (_) {}
  alert.remove();
}
const wanted = ['No', 'No Thanks', 'Not Now', 'Close', 'Cancel', 'いいえ', 'キャンセル', '閉じる', '今はしない'];
for (const button of document.querySelectorAll('button, [role="button"]')) {
  const text = (button.textContent || '').trim();
  if (wanted.some(label => text === label || text.includes(label))) button.click();
}
})()"#;
    let _ = page.evaluate(SCRIPT).await;
}

async fn set_layout(page: &Page, layout: Layout) -> Result<bool> {
    const OPEN_SETTINGS: &str = r#"(() => {
const aria = ['Reader settings', 'リーダー設定', '表示設定'];
const controls = [...document.querySelectorAll('button, [role="button"]')];
const target = controls.find(node => aria.includes(node.getAttribute('aria-label')) || (node.textContent || '').trim() === 'Aa');
if (!target) return false;
target.click();
return true;
})()"#;
    let opened = page
        .evaluate(OPEN_SETTINGS)
        .await
        .context("failed to open reader settings")?
        .into_value::<bool>()
        .context("reader settings response had an unexpected shape")?;
    if !opened {
        return Ok(false);
    }
    sleep(Duration::from_millis(500)).await;
    let labels = if layout == Layout::Single {
        ["Single Column", "単一列", "1列", "1 カラム", "1カラム"]
    } else {
        ["Two Columns", "見開き", "2列", "2 カラム", "2カラム"]
    };
    let labels = serde_json::to_string(&labels)?;
    let script = format!(
        r#"(() => {{
const labels = {labels};
const target = [...document.querySelectorAll('button, [role="button"], label')]
  .find(node => labels.some(label => (node.textContent || '').trim().includes(label)));
if (!target) return false;
target.click();
return true;
}})()"#
    );
    let selected = page
        .evaluate(script)
        .await
        .context("failed to select reader layout")?
        .into_value::<bool>()
        .context("reader layout response had an unexpected shape")?;
    sleep(Duration::from_millis(300)).await;
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use tempfile::tempdir;

    #[tokio::test]
    #[ignore = "requires local Google Chrome"]
    async fn background_page_turn_and_capture_preserve_the_active_tab() -> anyhow::Result<()> {
        use chromiumoxide::{Browser, BrowserConfig};
        use futures::StreamExt;
        let profile = tempdir()?;
        let config = BrowserConfig::builder()
            .chrome_executable(super::DEFAULT_CHROME)
            .new_headless_mode()
            .user_data_dir(profile.path())
            .build()
            .map_err(anyhow::Error::msg)?;
        let (mut browser, mut handler) = Browser::launch(config).await?;
        let events = tokio::spawn(async move { while handler.next().await.is_some() {} });
        let reader = browser.new_page("about:blank").await?;
        reader.set_content(r#"<body style="background:red"><button aria-label="Next page" onclick="document.body.style.background='blue'">Next</button></body>"#).await?;
        let other = browser.new_page("about:blank").await?;
        other.set_content("<input id='work'>").await?;
        other.bring_to_front().await?;
        other
            .evaluate("document.querySelector('input').focus()")
            .await?;
        let before = super::capture_viewport(&reader).await?;
        super::Navigation::Buttons.turn(&reader, false).await?; // no previous button on the cover
        super::Navigation::Buttons.turn(&reader, true).await?;
        let after = super::capture_viewport(&reader).await?;
        let focused = other.evaluate("document.visibilityState === 'visible' && document.hasFocus() && document.activeElement.id === 'work'")
            .await?.into_value::<bool>()?;
        browser.close().await?;
        events.abort();

        assert!(
            focused,
            "capturing the reader stole focus from the active input"
        );
        for (png, expected) in [(before, [255, 0, 0]), (after, [0, 0, 255])] {
            let image = image::load_from_memory(&png)?.to_rgb8();
            assert_eq!(
                image.get_pixel(image.width() / 2, image.height() / 2).0,
                expected
            );
        }
        Ok(())
    }

    use super::{chrome_launch_args, chrome_launch_command, profile_is_default_or_nested};

    #[test]
    fn normal_chrome_launch_args_do_not_advertise_automation() {
        let args = chrome_launch_args(
            Path::new("/tmp/kindle-profile"),
            9445,
            "https://read.amazon.co.jp/?asin=B0H6W8JQ6B",
            1920,
            1080,
            false,
        );

        assert!(args.iter().any(|arg| arg == "--remote-debugging-port=9445"));
        assert!(
            args.iter()
                .any(|arg| arg == "--user-data-dir=/tmp/kindle-profile")
        );
        assert!(
            args.iter()
                .any(|arg| arg == "https://read.amazon.co.jp/?asin=B0H6W8JQ6B")
        );
        assert!(!args.iter().any(|arg| arg.contains("enable-automation")));
        assert!(!args.iter().any(|arg| arg.contains("use-mock-keychain")));
        assert!(!args.iter().any(|arg| arg.contains("disable-sync")));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn normal_chrome_launch_uses_a_new_macos_app_instance() {
        let args = vec!["--remote-debugging-port=9445".to_owned()];
        let command = chrome_launch_command(
            Path::new("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
            &args,
        );
        let actual_args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(command.get_program(), "/usr/bin/open");
        assert_eq!(
            actual_args,
            [
                "-na",
                "/Applications/Google Chrome.app",
                "--args",
                "--remote-debugging-port=9445"
            ]
        );
    }

    #[test]
    fn default_chrome_profile_aliases_and_children_are_rejected() {
        let directory = tempdir().unwrap();
        let default = directory.path().join("Google/Chrome");
        let nested = default.join("Default");
        fs::create_dir_all(&nested).unwrap();

        assert!(profile_is_default_or_nested(&default, &default).unwrap());
        assert!(profile_is_default_or_nested(&nested, &default).unwrap());
        assert!(profile_is_default_or_nested(&default.join("../Chrome"), &default).unwrap());
        assert!(
            !profile_is_default_or_nested(&directory.path().join("kindle-profile"), &default)
                .unwrap()
        );
    }
}
