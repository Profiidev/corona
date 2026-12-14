use crate::{bar::BarState, overlay::root, popup::popup_options};
use corona_config::{ConfigProvider, placement::Placement};
use corona_utils::error::ErrorLogExt;
use gpui_kit::{
  AnyWindowHandle, App, AppContext, Bounds, Context, Div, ElementId, Focusable, Global,
  InteractiveElement, KeyDownEvent, ParentElement, Pixels, Render, Size, Stateful, Styled, Task,
  Window, component::ActiveTheme, div, px,
};

pub const WIDTH: f32 = 240.;
pub const ROW: f32 = 28.;
pub const SEPARATOR: f32 = 9.;
const PADDING: f32 = 4.;
const BORDER: f32 = 1.;
const GAP: f32 = 4.;

/// The open popup, and which opening is wanted: one that opens after a newer open, or a
/// close, is closed at once
#[derive(Default)]
struct OpenPopup {
  handle: Option<AnyWindowHandle>,
  wanted: u64,
}

impl Global for OpenPopup {}

fn close_open(cx: &mut App) {
  let state = cx.default_global::<OpenPopup>();
  state.wanted += 1;
  let handle = state.handle.take();
  if let Some(handle) = handle {
    let _ = handle.update(cx, |_, window, _| window.remove_window());
  }
}

pub fn size(content: f32) -> Size<Pixels> {
  Size::new(px(WIDTH), px(content.max(ROW) + PADDING * 2. + BORDER * 2.))
}

pub fn open<V: Render + Focusable>(
  anchor: Bounds<Pixels>,
  size: Size<Pixels>,
  window: &mut Window,
  cx: &mut App,
  build: impl FnOnce(&mut Window, &mut Context<V>) -> V + 'static,
) {
  let placement = BarState::placement(window, cx);
  open_at(anchor, size, placement, window, cx, build).detach();
}

pub fn open_at<V: Render + Focusable>(
  anchor: Bounds<Pixels>,
  size: Size<Pixels>,
  placement: Placement,
  window: &mut Window,
  cx: &mut App,
  build: impl FnOnce(&mut Window, &mut Context<V>) -> V + 'static,
) -> Task<bool> {
  // resolves to whether `build` ran: a popup closed again at once was built all the same
  close_open(cx);
  let wanted = cx.global::<OpenPopup>().wanted;
  let options = popup_options(
    window.window_handle(),
    anchor,
    placement,
    size,
    px(GAP),
    true,
  );
  let opening = cx.open_window(options, |window, cx| {
    let view = cx.new(|cx| build(window, cx));
    let focus = view.read(cx).focus_handle(cx);
    window.focus(&focus, cx);
    root(view, window, cx)
  });
  cx.spawn(async move |cx| {
    let Ok(handle) = opening.await.log_err() else {
      return false;
    };
    let handle = AnyWindowHandle::from(handle);
    cx.update(|cx| {
      let state = cx.global_mut::<OpenPopup>();
      if state.wanted == wanted {
        state.handle = Some(handle);
      } else {
        let _ = handle.update(cx, |_, window, _| window.remove_window());
      }
      true
    })
  })
}

pub fn frame<V: Focusable>(view: &V, cx: &mut Context<V>) -> Div {
  let theme = cx.theme();
  div()
    .track_focus(&view.focus_handle(cx))
    .on_key_down(|e: &KeyDownEvent, window, _| {
      if e.keystroke.key == "escape" {
        window.remove_window();
      }
    })
    .size_full()
    .flex()
    .flex_col()
    .p(px(PADDING))
    .bg(theme.tokens.background)
    .rounded(theme.radius)
    .border(px(BORDER))
    .border_color(
      cx.config()
        .theme
        .popup_border_color(theme.tokens.button_hover.color),
    )
    .text_color(theme.foreground)
}

pub fn row(id: impl Into<ElementId>, cx: &App) -> Stateful<Div> {
  div()
    .id(id)
    .flex()
    .items_center()
    .gap_2()
    .h(px(ROW))
    .px_2()
    .rounded(cx.theme().radius)
    .text_sm()
}

pub fn separator(cx: &App) -> Div {
  div()
    .h(px(SEPARATOR))
    .flex()
    .items_center()
    .child(div().h(px(1.)).w_full().bg(cx.theme().border))
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn size_keeps_one_row() {
    assert_eq!(size(0.), size(ROW));
    assert_eq!(size(-5.), size(ROW));
    let tall = size(100.);
    assert_eq!(tall.width, px(WIDTH));
    // the frame adds padding and border on both sides
    assert_eq!(tall.height - size(50.).height, px(50.));
    assert!(tall.height > px(100.));
  }
}
