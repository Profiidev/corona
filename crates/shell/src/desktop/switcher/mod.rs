mod view;

use anyhow::{Context as _, Result};
use corona_compositor::{Compositor, CompositorExt};
use corona_config::ConfigProvider;
use corona_utils::display::display_id_for;
use gpui_kit::{
  AnyWindowHandle, App, AppContext, Entity, Global, WeakEntity, WindowBackgroundAppearance,
};

use crate::{desktop::switcher::view::Switcher, ipc::windows::switcher::Options};
use corona_surface::overlay::{OverlayState, fullscreen_options, root};

const NAMESPACE: &str = "corona_switcher";

pub struct SwitcherState {
  overlays: Vec<AnyWindowHandle>,
  view: WeakEntity<Switcher>,
  /// Keeps the view while its window opens
  opening: Option<Entity<Switcher>>,
}

impl Global for SwitcherState {}

pub fn init(cx: &mut App) {
  view::bind_keys(cx);
}

impl OverlayState for SwitcherState {
  fn overlays(&self) -> &[AnyWindowHandle] {
    &self.overlays
  }

  fn overlays_mut(&mut self) -> &mut Vec<AnyWindowHandle> {
    &mut self.overlays
  }
}

impl SwitcherState {
  pub(crate) fn cycle(options: Options, cx: &mut App) -> Result<()> {
    // steps need the window's modifiers
    if Self::get(cx).is_some_and(|s| s.opening.is_some()) {
      return Ok(());
    }
    if let Some(state) = Self::get(cx)
      && let (Some(view), Some(handle)) = (state.view.upgrade(), state.overlays.first().copied())
    {
      handle.update(cx, |_, window, cx| {
        let shift = window.modifiers().shift;
        view.update(cx, |view, cx| view.step(shift, cx));
      })?;
      return Ok(());
    }

    // window positions have no event
    Compositor::refresh_windows(cx)?;
    let monitor = cx.compositor().active_monitor(cx).name.clone();
    let current_monitor =
      options.current_monitor || cx.config().window_switcher.current_monitor_only;
    let filter = current_monitor.then(|| monitor.clone());
    if view::order(options.mode, filter.as_deref(), cx).is_empty() {
      return Ok(());
    }
    let display = display_id_for(&monitor, cx).context("no display for the focused monitor")?;
    let mut window_options = fullscreen_options(NAMESPACE, display);
    window_options.window_background = WindowBackgroundAppearance::Transparent;

    let switcher = cx.new(|cx| Switcher::new(options, filter, cx));
    cx.set_global(SwitcherState {
      overlays: Vec::new(),
      view: switcher.downgrade(),
      opening: Some(switcher.clone()),
    });
    let opening = cx.open_window(window_options, {
      let switcher = switcher.clone();
      move |window, cx| {
        let focus = switcher.read(cx).focus.clone();
        window.focus(&focus, cx);
        root(switcher, window, cx)
      }
    });
    cx.spawn(async move |cx| {
      let opened = opening.await;
      cx.update(|cx| {
        let state = Self::get(cx).filter(|s| s.opening.as_ref() == Some(&switcher));
        match (opened, state) {
          (Ok(handle), Some(state)) => {
            state.overlays.push(handle.into());
            state.opening = None;
          }
          // closed while it opened
          (Ok(handle), None) => {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
          }
          (Err(e), state) => {
            tracing::error!("Failed to open the window switcher: {e:#}");
            if state.is_some() {
              cx.remove_global::<SwitcherState>();
            }
          }
        }
      });
    })
    .detach();
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{desktop::taskbar::tests::window, ipc::windows::switcher::Mode};
  use corona_surface::testing::{FakeCompositor, setup, workspace};
  use gpui_kit::{self as gpui, TestAppContext};

  #[gpui::test]
  fn nothing_to_switch_opens_nothing(cx: &mut TestAppContext) {
    setup(FakeCompositor::default(), cx);
    for mode in [Mode::Window, Mode::Workspace] {
      let options = Options {
        mode,
        ..Default::default()
      };
      cx.update(|cx| SwitcherState::cycle(options, cx)).unwrap();
      assert!(!cx.update(|cx| cx.has_global::<SwitcherState>()));
    }
  }

  #[gpui::test]
  fn other_monitor_only_counts_without_filter(cx: &mut TestAppContext) {
    // the focused monitor is DP-1, the only window is on HDMI-A-1
    setup(
      FakeCompositor {
        workspaces: vec![workspace("2", "HDMI-A-1")],
        windows: vec![gpui_window("2")],
        ..Default::default()
      },
      cx,
    );
    let options = Options {
      current_monitor: true,
      ..Default::default()
    };
    cx.update(|cx| SwitcherState::cycle(options, cx)).unwrap();
    assert!(!cx.update(|cx| cx.has_global::<SwitcherState>()));
    // without the filter there is a window, but no display for DP-1 in tests
    assert!(
      cx.update(|cx| SwitcherState::cycle(Options::default(), cx))
        .is_err()
    );
    assert!(!cx.update(|cx| cx.has_global::<SwitcherState>()));
  }

  fn gpui_window(workspace: &str) -> corona_compositor::types::Window {
    corona_compositor::types::Window {
      workspace: workspace.into(),
      ..window("0x1", "kitty", 100, 100)
    }
  }
}
