use std::time::Duration;

use anyhow::Result;
use corona_compositor::CompositorExt;
use corona_config::{ConfigProvider, OsdPosition};
use corona_utils::display::display_id_for;
use gpui_kit::{
  AnyView, AnyWindowHandle, App, AppContext, Context, DisplayId, Entity, Global, IntoElement,
  ParentElement, Pixels, Render, SharedString, Size, Styled, Task, Window, WindowOptions,
  component::ActiveTheme,
  div,
  layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
  px,
};

use tracing::error;

use crate::overlay::{layer_options, root};

const NAMESPACE: &str = "corona_osd";
const BORDER: f32 = 2.;

mod views;

pub use views::{LevelOsd, ToggleOsd, on_change, toggle_on_change};

/// An on-screen display, one type per kind the settings can turn off
pub trait Osd: Render {
  /// The key in `osd.kinds`
  const KIND: &'static str;

  /// The settings' name for this kind
  fn title() -> SharedString;
  fn description() -> SharedString;
  fn size(&self, cx: &App) -> Size<Pixels>;
}

/// An [`Osd`] kind `$name` wrapping the shared view `$view` ([`LevelOsd`] or [`ToggleOsd`]),
/// titled by the i18n keys `$title` and `$description` of the calling crate
#[macro_export]
macro_rules! osd_kind {
  ($name:ident($view:ty), $kind:literal, $title:literal, $description:literal) => {
    pub struct $name(pub $view);

    impl From<$view> for $name {
      fn from(view: $view) -> Self {
        Self(view)
      }
    }

    impl $crate::osd::Osd for $name {
      const KIND: &'static str = $kind;

      fn title() -> ::gpui_kit::SharedString {
        ::rust_i18n::t!($title).into()
      }

      fn description() -> ::gpui_kit::SharedString {
        ::rust_i18n::t!($description).into()
      }

      fn size(&self, _: &::gpui_kit::App) -> ::gpui_kit::Size<::gpui_kit::Pixels> {
        self.0.size()
      }
    }

    impl ::gpui_kit::Render for $name {
      fn render(
        &mut self,
        _: &mut ::gpui_kit::Window,
        cx: &mut ::gpui_kit::Context<Self>,
      ) -> impl ::gpui_kit::IntoElement {
        self.0.view(cx)
      }
    }
  };
}

/// A registered OSD kind, for the settings to list
pub struct OsdKind {
  pub id: &'static str,
  pub title: fn() -> SharedString,
  pub description: fn() -> SharedString,
}

/// The OSD kinds, in the order they registered
#[derive(Default)]
pub struct OsdRegistry {
  kinds: Vec<OsdKind>,
}

impl Global for OsdRegistry {}

impl OsdRegistry {
  pub fn register<T: Osd>(&mut self) -> &mut Self {
    if !self.kinds.iter().any(|k| k.id == T::KIND) {
      self.kinds.push(OsdKind {
        id: T::KIND,
        title: T::title,
        description: T::description,
      });
    }
    self
  }

  pub fn kinds(&self) -> &[OsdKind] {
    &self.kinds
  }
}

struct Shown {
  kind: &'static str,
  display: Option<DisplayId>,
  size: Size<Pixels>,
  /// `None` while the window opens
  handle: Option<AnyWindowHandle>,
  view: Entity<BaseOsd>,
  _hide: Task<()>,
}

#[derive(Default)]
pub struct OsdState {
  shown: Option<Shown>,
}

impl Global for OsdState {}

impl OsdState {
  pub fn init(cx: &mut App) {
    cx.set_global(OsdState::default());
  }

  /// Shows `osd` unless the OSD, or its kind, is turned off in the settings
  pub fn show<T: Osd>(osd: T, cx: &mut App) -> Result<()> {
    if !cx.config().osd.shows(T::KIND) {
      return Ok(());
    }
    let monitor = cx.compositor().active_monitor(cx).name.clone();
    let display = display_id_for(&monitor, cx);
    let content = osd.size(cx);
    let border = cx.config().theme.popup_border(BORDER);
    let size = Size::new(
      content.width + px(border * 2.),
      content.height + px(border * 2.),
    );
    let timeout = Duration::from_millis(cx.config().osd.hide_delay_ms);
    let view: AnyView = cx.new(|_| osd).into();

    let reused = cx
      .global_mut::<OsdState>()
      .shown
      .take_if(|s| s.display == display)
      // a window the compositor closed is opened again
      .filter(|s| s.handle.is_none_or(|h| h.update(cx, |_, _, _| ()).is_ok()));
    let (handle, base) = match reused {
      Some(shown) => {
        shown.view.update(cx, |base, cx| {
          base.content = view;
          cx.notify();
        });
        if let Some(handle) = shown.handle
          && shown.size != size
        {
          let _ = handle.update(cx, |_, window, _| window.resize(size));
        }
        (shown.handle, shown.view)
      }
      None => {
        Self::hide(cx);
        let base = cx.new(|_| BaseOsd { content: view });
        Self::open(base.clone(), size, display, cx);
        (None, base)
      }
    };

    let hide = cx.spawn(async move |cx| {
      cx.background_executor().timer(timeout).await;
      cx.update(Self::hide);
    });
    cx.global_mut::<OsdState>().shown = Some(Shown {
      kind: T::KIND,
      display,
      size,
      handle,
      view: base,
      _hide: hide,
    });
    Ok(())
  }

  /// Opens the window showing `base`, kept once open if `base` is still the one shown
  fn open(base: Entity<BaseOsd>, size: Size<Pixels>, display: Option<DisplayId>, cx: &mut App) {
    let config = &cx.config().osd;
    let (anchor, margin) = edge(config.position, px(config.offset));
    let opening = cx.open_window(
      WindowOptions {
        inactive_frame_interval: None,
        ..layer_options(
          LayerShellOptions {
            anchor,
            exclusive_zone: None,
            exclusive_edge: None,
            margin: Some(margin),
            layer: Layer::Overlay,
            namespace: NAMESPACE.to_string(),
            keyboard_interactivity: KeyboardInteractivity::None,
          },
          display,
          size,
        )
      },
      {
        let base = base.clone();
        move |window, cx| {
          window.set_input_region(Some(&[]));
          root(base, window, cx)
        }
      },
    );
    cx.spawn(async move |cx| {
      let opened = opening.await.map(AnyWindowHandle::from);
      cx.update(|cx| {
        let state = cx.global_mut::<OsdState>();
        let shown = state
          .shown
          .as_mut()
          .filter(|s| s.view == base && s.handle.is_none());
        match (opened, shown) {
          (Ok(handle), Some(shown)) => {
            shown.handle = Some(handle);
            // reused for a differently sized OSD while it opened
            if shown.size != size {
              let size = shown.size;
              let _ = handle.update(cx, |_, window, _| window.resize(size));
            }
          }
          // hidden, or replaced, while it opened
          (Ok(handle), None) => {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
          }
          (Err(e), shown) => {
            error!("Failed to open the OSD: {e:#}");
            if shown.is_some() {
              state.shown = None;
            }
          }
        }
      });
    })
    .detach();
  }

  pub fn hide(cx: &mut App) {
    let Some(shown) = cx.global_mut::<OsdState>().shown.take() else {
      return;
    };
    if let Some(handle) = shown.handle {
      let _ = handle.update(cx, |_, window, _| window.remove_window());
    }
  }

  pub fn hide_osd<T: Osd>(cx: &mut App) {
    if cx
      .global::<OsdState>()
      .shown
      .as_ref()
      .is_some_and(|s| s.kind == T::KIND)
    {
      Self::hide(cx);
    }
  }
}

/// The edge an OSD sits on, and its margins: top, right, bottom, left
fn edge(position: OsdPosition, offset: Pixels) -> (Anchor, (Pixels, Pixels, Pixels, Pixels)) {
  let zero = px(0.);
  match position {
    OsdPosition::TopCenter => (Anchor::TOP, (offset, zero, zero, zero)),
    OsdPosition::BottomCenter => (Anchor::BOTTOM, (zero, zero, offset, zero)),
    OsdPosition::CenterLeft => (Anchor::LEFT, (zero, zero, zero, offset)),
    OsdPosition::CenterRight => (Anchor::RIGHT, (zero, offset, zero, zero)),
  }
}

struct BaseOsd {
  content: AnyView,
}

impl Render for BaseOsd {
  fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    let theme = cx.theme();
    let config = cx.config();
    div()
      .size_full()
      .bg(
        theme
          .tokens
          .background
          .opacity(config.osd.background_opacity),
      )
      .rounded(theme.radius * 2)
      .border(px(config.theme.popup_border(BORDER)))
      .border_color(theme.tokens.button_hover)
      .overflow_hidden()
      .child(self.content.clone())
  }
}

pub trait OsdExt {
  fn show_osd<T: Osd>(&mut self, osd: T) -> Result<()>;
  fn hide_osd<T: Osd>(&mut self);
  fn osd_mut(&mut self) -> &mut OsdRegistry;
  fn osds(&self) -> &[OsdKind];
}

impl OsdExt for App {
  fn osd_mut(&mut self) -> &mut OsdRegistry {
    self.default_global::<OsdRegistry>()
  }

  fn osds(&self) -> &[OsdKind] {
    self.try_global::<OsdRegistry>().map_or(&[], |r| r.kinds())
  }

  fn show_osd<T: Osd>(&mut self, osd: T) -> Result<()> {
    OsdState::show(osd, self)
  }

  fn hide_osd<T: Osd>(&mut self) {
    OsdState::hide_osd::<T>(self)
  }
}

#[cfg(test)]
mod tests {
  use gpui_kit::{TestAppContext, size};

  use super::*;
  use crate::test_support::{self, OsdA, OsdB, draw_all, windows};

  fn delay(cx: &mut TestAppContext) -> Duration {
    cx.update(|cx| Duration::from_millis(cx.config().osd.hide_delay_ms))
  }

  /// What is shown, once its window is open
  fn shown(cx: &mut TestAppContext) -> Option<(&'static str, AnyWindowHandle, Size<Pixels>)> {
    cx.run_until_parked();
    cx.update(|cx| {
      let s = cx.global::<OsdState>().shown.as_ref()?;
      Some((s.kind, s.handle?, s.size))
    })
  }

  #[gpui_kit::test]
  fn showing_again_while_it_opens_opens_one_window(cx: &mut TestAppContext) {
    test_support::setup(cx);
    let before = windows(cx);
    cx.update(|cx| {
      cx.show_osd(OsdA).unwrap();
      cx.show_osd(OsdB).unwrap();
    });
    let (name, handle, size_b) = shown(cx).unwrap();
    assert_eq!(name, OsdB::KIND);
    assert_eq!(size_b, size(px(204.), px(34.)));
    assert_eq!(windows(cx), before + 1);
    let bounds = cx.update(|cx| handle.update(cx, |_, window, _| window.bounds().size));
    assert_eq!(bounds.unwrap(), size_b);
  }

  #[gpui_kit::test]
  fn hiding_while_it_opens_opens_none(cx: &mut TestAppContext) {
    test_support::setup(cx);
    let before = windows(cx);
    cx.update(|cx| {
      cx.show_osd(OsdA).unwrap();
      OsdState::hide(cx);
    });
    cx.run_until_parked();
    assert!(shown(cx).is_none());
    assert_eq!(windows(cx), before);
  }

  #[test]
  fn edge_puts_the_offset_on_the_anchored_side() {
    let o = px(7.);
    let z = px(0.);
    assert_eq!(edge(OsdPosition::TopCenter, o), (Anchor::TOP, (o, z, z, z)));
    assert_eq!(
      edge(OsdPosition::CenterRight, o),
      (Anchor::RIGHT, (z, o, z, z))
    );
    assert_eq!(
      edge(OsdPosition::BottomCenter, o),
      (Anchor::BOTTOM, (z, z, o, z))
    );
    assert_eq!(
      edge(OsdPosition::CenterLeft, o),
      (Anchor::LEFT, (z, z, z, o))
    );
  }

  #[gpui_kit::test]
  fn show_reuses_the_window_and_follows_the_size(cx: &mut TestAppContext) {
    test_support::setup(cx);
    let before = windows(cx);
    cx.update(|cx| cx.show_osd(OsdA).unwrap());
    let (name, handle, size_a) = shown(cx).unwrap();
    assert_eq!(name, OsdA::KIND);
    // the popup border goes around the content
    assert_eq!(size_a, size(px(104.), px(34.)));
    assert_eq!(windows(cx), before + 1);
    draw_all(cx);

    cx.update(|cx| cx.show_osd(OsdB).unwrap());
    let (name, again, size_b) = shown(cx).unwrap();
    assert_eq!(name, OsdB::KIND);
    assert!(again == handle);
    assert_eq!(size_b, size(px(204.), px(34.)));
    assert_eq!(windows(cx), before + 1);
    draw_all(cx);
  }

  #[gpui_kit::test]
  fn without_borders_the_size_is_the_content(cx: &mut TestAppContext) {
    test_support::setup(cx);
    cx.update(|cx| {
      cx.global_mut::<corona_config::Config>().theme.popup_borders = false;
      cx.show_osd(OsdA).unwrap();
    });
    assert_eq!(shown(cx).unwrap().2, size(px(100.), px(30.)));
  }

  #[gpui_kit::test]
  fn hides_after_the_delay_and_showing_restarts_it(cx: &mut TestAppContext) {
    test_support::setup(cx);
    let delay = delay(cx);
    let before = windows(cx);
    cx.update(|cx| cx.show_osd(OsdA).unwrap());
    cx.executor().advance_clock(delay / 2);
    cx.update(|cx| cx.show_osd(OsdA).unwrap());
    cx.executor().advance_clock(delay / 2 + delay / 4);
    assert!(shown(cx).is_some());
    cx.executor().advance_clock(delay);
    assert!(shown(cx).is_none());
    assert_eq!(windows(cx), before);
  }

  #[gpui_kit::test]
  fn another_display_opens_a_new_window(cx: &mut TestAppContext) {
    test_support::setup(cx);
    let before = windows(cx);
    cx.update(|cx| cx.show_osd(OsdA).unwrap());
    let (_, first, _) = shown(cx).unwrap();
    cx.update(|cx| {
      cx.global_mut::<OsdState>().shown.as_mut().unwrap().display = Some(DisplayId::new(99));
      cx.show_osd(OsdA).unwrap();
    });
    let (_, second, _) = shown(cx).unwrap();
    assert!(first != second);
    cx.run_until_parked();
    assert_eq!(windows(cx), before + 1);
  }

  #[gpui_kit::test]
  fn hide_osd_only_hides_its_own(cx: &mut TestAppContext) {
    test_support::setup(cx);
    let before = windows(cx);
    cx.update(|cx| {
      OsdState::hide(cx);
      cx.hide_osd::<OsdA>();
      cx.show_osd(OsdA).unwrap();
      cx.hide_osd::<OsdB>();
    });
    assert_eq!(shown(cx).unwrap().0, OsdA::KIND);
    cx.update(|cx| cx.hide_osd::<OsdA>());
    assert!(shown(cx).is_none());
    cx.run_until_parked();
    assert_eq!(windows(cx), before);
  }

  #[gpui_kit::test]
  fn opens_on_every_edge(cx: &mut TestAppContext) {
    test_support::setup(cx);
    for position in [
      OsdPosition::TopCenter,
      OsdPosition::BottomCenter,
      OsdPosition::CenterLeft,
      OsdPosition::CenterRight,
    ] {
      cx.update(|cx| {
        cx.global_mut::<corona_config::Config>().osd.position = position;
        OsdState::hide(cx);
        cx.show_osd(OsdA).unwrap();
      });
      draw_all(cx);
    }
  }
}
