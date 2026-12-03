use anyhow::{Context, Result};
use chromiumoxide::page::Page;
use serde::Deserialize;

#[derive(Clone, Copy, Debug, Deserialize)]
pub(super) struct ReaderState {
    pub(super) minimum: Option<i64>,
    pub(super) maximum: Option<i64>,
    current: Option<i64>,
    pub(super) top: Option<i64>,
    bottom: Option<i64>,
    pub(super) has_next: bool,
    #[serde(skip)]
    pub(super) source: PositionSource,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum PositionSource {
    #[default]
    Renderer,
    Location,
    Scrubber,
}

pub(super) struct Reader<'a> {
    pub(super) page: &'a Page,
    pub(super) source: PositionSource,
}

impl Reader<'_> {
    pub(super) async fn state(&self) -> Result<ReaderState> {
        match self.source {
            PositionSource::Renderer => renderer_state(self.page)
                .await?
                .context("Kindle renderer position is unavailable"),
            source => reader_footer(self.page)
                .await?
                .state(source)
                .context("Kindle footer position is unavailable"),
        }
    }
}

impl ReaderState {
    pub(super) fn progress(self) -> Option<i64> {
        self.bottom
            .filter(|value| *value > 0)
            .or(self.current.filter(|value| *value > 0))
    }
}

pub(super) async fn initial_reader_state(page: &Page, has_range: bool) -> Result<ReaderState> {
    if let Some(state) = renderer_state(page).await? {
        return Ok(state);
    }
    let footer = reader_footer(page).await?;
    // Full captures need one position scale even when the cover shows a location and
    // the body shows print page numbers. Explicit ranges prefer Kindle locations.
    let sources = if has_range {
        [PositionSource::Location, PositionSource::Scrubber]
    } else {
        [PositionSource::Scrubber, PositionSource::Location]
    };
    sources.into_iter().find_map(|source| footer.state(source)).context(
        "Kindle position is unavailable; finish Reader prompts in Chrome and keep the book open",
    )
}

async fn renderer_state(page: &Page) -> Result<Option<ReaderState>> {
    const SCRIPT: &str = r#"(() => {
try {
const renderer = globalThis.KindleRenderer;
const finite = value => value != null && Number.isFinite(Number(value)) ? Math.trunc(Number(value)) : null;
const range = renderer.getPagePositionRange?.() ?? {};
return {
  minimum: finite(renderer.getMinimumPosition?.()),
  maximum: finite(renderer.getMaximumPosition?.()),
  current: finite(renderer.getPosition?.()),
  top: finite(range.currentTopOfPage),
  bottom: finite(range.currentBottomOfPage),
  has_next: Boolean(renderer.hasNextScreen?.())
};
} catch (_) {
  return {
    minimum: null,
    maximum: null,
    current: null,
    top: null,
    bottom: null,
    has_next: false
  };
}
})()"#;
    let state = page
        .evaluate(SCRIPT)
        .await
        .context("failed to read Kindle position")?
        .into_value::<ReaderState>()
        .context("Kindle position response had an unexpected shape")?;
    Ok(
        (state.minimum.is_some() && state.maximum.is_some() && state.progress().is_some())
            .then_some(state),
    )
}

async fn reader_footer(page: &Page) -> Result<ReaderFooter> {
    page
        .evaluate(r#"(() => {
            const bar = document.querySelector('#kr-scrubber-bar');
            return {
                text: document.querySelector('[role="contentinfo"], ion-footer')?.textContent
                    || document.body?.innerText || '',
                scrubber: bar && [bar.min, bar.max, bar.value].every(Number.isSafeInteger)
                    ? {min: bar.min, max: bar.max, value: bar.value, rtl: bar.classList.contains('rtl')}
                    : null
            };
        })()"#)
        .await
        .context("failed to read the visible Kindle location")?
        .into_value::<ReaderFooter>()
        .context("Kindle footer had an unexpected shape")
}

#[derive(Deserialize)]
struct ReaderFooter {
    text: String,
    scrubber: Option<ReaderScrubber>,
}

impl ReaderFooter {
    fn state(&self, source: PositionSource) -> Option<ReaderState> {
        match source {
            PositionSource::Location => reader_state_from_text(&self.text),
            PositionSource::Scrubber => self.scrubber.as_ref()?.state(),
            PositionSource::Renderer => None,
        }
    }
}

#[derive(Deserialize)]
struct ReaderScrubber {
    min: i64,
    max: i64,
    value: i64,
    rtl: bool,
}

impl ReaderScrubber {
    fn state(&self) -> Option<ReaderState> {
        if self.min >= self.max || !(self.min..=self.max).contains(&self.value) {
            return None;
        }
        // The vertical Japanese reader counts down as the book advances.
        let offset = if self.rtl {
            self.max - self.value
        } else {
            self.value - self.min
        };
        Some(visible_reader_state(
            offset + 1,
            self.max - self.min + 1,
            PositionSource::Scrubber,
        ))
    }
}

fn reader_state_from_text(text: &str) -> Option<ReaderState> {
    let rest = ["位置", "Location"]
        .into_iter()
        .find_map(|marker| text.find(marker).map(|index| &text[index + marker.len()..]))?;
    let mut numbers = Vec::with_capacity(2);
    let mut digits = String::new();
    for character in rest.chars() {
        if character.is_ascii_digit() {
            digits.push(character);
        } else if character == ',' && !digits.is_empty() {
            continue;
        } else if !digits.is_empty() {
            numbers.push(digits.parse::<i64>().ok()?);
            digits.clear();
            if numbers.len() == 2 {
                break;
            }
        }
    }
    if numbers.len() < 2 && !digits.is_empty() {
        numbers.push(digits.parse::<i64>().ok()?);
    }
    let [current, total] = *numbers.first_chunk::<2>()?;
    if current <= 0 || total <= 0 || current > total {
        return None;
    }
    Some(visible_reader_state(
        current,
        total,
        PositionSource::Location,
    ))
}

fn visible_reader_state(current: i64, total: i64, source: PositionSource) -> ReaderState {
    ReaderState {
        minimum: Some(1),
        maximum: Some(total),
        current: Some(current),
        top: Some(current),
        bottom: Some(current),
        has_next: current < total,
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::reader_state_from_text;

    #[test]
    fn scrubber_position_stays_on_one_scale_across_footer_formats() {
        use super::{PositionSource, ReaderFooter, ReaderScrubber};
        let mut footer = ReaderFooter {
            text: "位置1/5520".into(),
            scrubber: Some(ReaderScrubber {
                min: 0,
                max: 239274,
                value: 239274,
                rtl: true,
            }),
        };
        let cover = footer.state(PositionSource::Scrubber).unwrap();
        assert_eq!((cover.current, cover.maximum), (Some(1), Some(239275)));
        assert_eq!(
            footer.state(PositionSource::Location).unwrap().maximum,
            Some(5520)
        );
        footer.text = "2/447ページ".into();
        footer.scrubber.as_mut().unwrap().value = 239270;
        assert!(footer.state(PositionSource::Location).is_none());
        let next = footer.state(PositionSource::Scrubber).unwrap();
        assert_eq!((next.current, next.maximum), (Some(5), cover.maximum));
        let bar = ReaderScrubber {
            min: 10,
            max: 20,
            value: 20,
            rtl: false,
        };
        assert_eq!(bar.state().unwrap().progress(), Some(11));
        assert!(!bar.state().unwrap().has_next);
        assert!(ReaderScrubber { value: 25, ..bar }.state().is_none());
    }

    #[test]
    fn visible_location_text_is_a_fallback_when_the_private_api_is_unavailable() {
        let japanese = reader_state_from_text(
            "ヒトとＡＩ (岩波新書)\n位置1039/2352  ●  41%\n読書速度を学習中...",
        )
        .unwrap();
        let english = reader_state_from_text("Location 1,028 of 2,352 41%").unwrap();

        assert_eq!(japanese.current, Some(1039));
        assert_eq!(japanese.maximum, Some(2352));
        assert!(japanese.has_next);
        assert_eq!(japanese.source, super::PositionSource::Location);
        assert_eq!(english.current, Some(1028));
        assert_eq!(english.maximum, Some(2352));
    }
}
