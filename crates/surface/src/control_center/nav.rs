use std::rc::Rc;

use corona_components::components::card::CardExt;
use corona_config::ConfigProvider;
use gpui_kit::{
  App, IntoElement, ParentElement, RenderOnce, Styled, Window,
  component::{
    ActiveTheme,
    button::{Button, ButtonVariant, ButtonVariants},
    scroll::ScrollableElement,
  },
  div,
  prelude::FluentBuilder,
  px,
};

use crate::control_center::ControlCenterExt;

#[derive(IntoElement)]
pub struct ControlCenterNav {
  selected: &'static str,
  #[allow(clippy::type_complexity)]
  on_click: Option<Rc<dyn Fn(&'static str, &mut Window, &mut App) + 'static>>,
}

impl ControlCenterNav {
  pub const WIDTH: f32 = 50.0;

  pub fn new(selected: &'static str) -> Self {
    ControlCenterNav {
      selected,
      on_click: None,
    }
  }

  pub fn on_click<F>(mut self, f: F) -> Self
  where
    F: Fn(&'static str, &mut Window, &mut App) + 'static,
  {
    self.on_click = Some(Rc::new(f));
    self
  }
}

impl RenderOnce for ControlCenterNav {
  fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
    let theme = cx.theme();
    let on_click = self.on_click;

    div()
      .w(px(Self::WIDTH))
      .h_full()
      .card(cx)
      .bg(theme.tokens.accent)
      .child(
        div()
          .p_2()
          .flex()
          .flex_col()
          .gap_1()
          .overflow_y_scrollbar()
          .children(
            (cx.control_center())
              .sidebar(&cx.config().control_center)
              .into_iter()
              .map(|page| {
                let id = page.id;
                Button::new(id)
                  .with_variant(if self.selected == id {
                    ButtonVariant::Primary
                  } else {
                    ButtonVariant::Ghost
                  })
                  .tooltip((page.title)())
                  .cursor_pointer()
                  .icon((page.icon)())
                  .when_some(on_click.clone(), |button, on_click| {
                    button.on_click(move |_, window, cx| on_click(id, window, cx))
                  })
              }),
          ),
      )
  }
}

#[cfg(test)]
mod tests {
  use std::cell::RefCell;

  use gpui_kit::{
    self as gpui, AppContext as _, Context, Render, TestAppContext, WindowOptions,
    test::TestWindowExt,
  };

  use super::*;

  struct Host(Rc<RefCell<Vec<&'static str>>>);

  impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
      let clicks = self.0.clone();
      ControlCenterNav::new("audio").on_click(move |page, _, _| clicks.borrow_mut().push(page))
    }
  }

  #[gpui::test]
  fn click_selects_page(cx: &mut TestAppContext) {
    cx.update(|cx| {
      gpui_kit::init(cx);
      cx.set_global(corona_config::Config::default());
      crate::control_center::test_pages::register(cx);
    });
    let clicks = Rc::new(RefCell::new(vec![]));
    let opening = cx.update(|cx| {
      let clicks = clicks.clone();
      gpui_kit::open_window(WindowOptions::default(), cx, move |_, cx| {
        cx.new(|_| Host(clicks))
      })
    });
    let (window, _) = cx.foreground_executor().block_test(opening).unwrap();
    cx.update_window(window, |_, window, cx| {
      window.render_frame(cx);
      for page in ["dashboard", "audio", "weather", "media"] {
        assert!(window.try_find(page).is_some(), "{page}");
      }
      // the test platform never reports the pointer over a window, so no hitbox is hovered
      // and clicks do not land; the keyboard activates buttons instead
      for target in ["weather", "audio"] {
        for _ in 0..30 {
          if window.find(target).focused() == Some(true) {
            break;
          }
          window.focus_next(cx);
          window.render_frame(cx);
        }
        assert_eq!(window.find(target).focused(), Some(true), "{target}");
        window.press("space", cx);
      }
    })
    .unwrap();
    assert_eq!(*clicks.borrow(), ["weather", "audio"]);
  }
}
