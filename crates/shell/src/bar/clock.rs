use std::time::Duration;

use corona_surface::{
  bar::{BarStyle, Widget},
  panel::WidgetPanelExt,
};
use corona_utils::error::ErrorLogExt;
use gpui_kit::{
  Context, InteractiveElement, IntoElement, ParentElement, Render, StatefulInteractiveElement,
  Styled, Task, Window, div,
};
use jiff::ZonedDateTime;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::panel::calendar::CalendarPanel;
use corona_components::i18n::format_time;
use corona_surface::control_center::Standalone;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
  /// strftime pattern
  pub format: String,
}

impl Default for Options {
  fn default() -> Self {
    Self {
      format: "%H:%M %a, %b %-d".to_string(),
    }
  }
}

/// Whether `format` shows seconds, so the clock ticks every second instead of every minute
fn needs_seconds(format: &str) -> bool {
  let mut chars = format.chars();
  while let Some(c) = chars.next() {
    if c != '%' {
      continue;
    }
    // skip flags, width, precision and colons between `%` and the specifier
    let spec = chars.find(|c| !matches!(c, '-' | '_' | '0'..='9' | '^' | '#' | '.' | ':'));
    if matches!(spec, Some('S' | 'T' | 's' | 'r' | 'X' | 'c')) {
      return true;
    }
  }
  false
}

pub struct Clock {
  format: String,
  _ticker: Task<()>,
}

impl Widget for Clock {
  const NAME: &'static str = "clock";
  type Options = Options;

  fn init(cx: &mut Context<'_, Self>, _display_id: Uuid, options: Self::Options) -> Self {
    let seconds = needs_seconds(&options.format);
    let ticker = cx.spawn(async move |this, cx| {
      loop {
        let wait = match seconds {
          true => 1,
          false => 60 - u64::from(ZonedDateTime::now().second().unsigned_abs()),
        };
        cx.background_executor()
          .timer(Duration::from_secs(wait.max(1)))
          .await;
        if this.update(cx, |_, cx| cx.notify()).is_err() {
          break;
        }
      }
    });
    Self {
      format: options.format,
      _ticker: ticker,
    }
  }
}

impl Render for Clock {
  fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    div()
      .id("clock")
      .bar_pill(window, cx)
      .cursor_pointer()
      .text_sm()
      .child(format_time(&self.format, &ZonedDateTime::now()))
      .on_click(cx.listener(|_, _, window, cx| {
        let _ = cx
          .toggle_panel::<Standalone<CalendarPanel>>(window)
          .log_err();
      }))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn needs_seconds() {
    for format in ["%H:%M:%S", "%T", "%s", "%r", "%X", "%c"] {
      assert!(super::needs_seconds(format), "{format}");
    }
    for format in ["%H:%M", "%a %b %-d", "", &Options::default().format] {
      assert!(!super::needs_seconds(format), "{format}");
    }
  }

  #[test]
  fn needs_seconds_with_flags() {
    assert!(super::needs_seconds("%H:%M:%-S"));
    assert!(super::needs_seconds("%_S"));
    assert!(super::needs_seconds("%0S"));
    assert!(super::needs_seconds("%^5T"));
    // an escaped percent sign is not a specifier
    assert!(!super::needs_seconds("100%%S"));
  }
}
