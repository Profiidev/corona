use std::collections::{BTreeSet, HashMap};

use anyhow::{Context as _, Result};
use corona_compositor::CompositorExt;
use corona_config::placement::Placement;
use corona_utils::display::display_id_for;
use gpui_kit::{
  App, AppContext, Bounds, Context, DisplayId, Entity, EntityId, Global, IntoElement, Pixels,
  Render, Size, WeakEntity, Window, WindowOptions, div,
  layer_shell::{Anchor, KeyboardInteractivity, Layer, LayerShellOptions},
};
use tracing::error;

use crate::{
  bar::{BarState, Widget, base::Bar},
  overlay::{layer_options, root},
  panel::{
    PANEL_NAME,
    align::Align,
    base::BasePanel,
    variants::{Panel, PanelData},
  },
};

struct OpenPanel {
  display: Option<DisplayId>,
  align: Align,
  opener: Option<EntityId>,
  /// `None` while its window opens
  view: Option<WeakEntity<BasePanel>>,
  /// Which opening made it: a window that opens for one no longer here is closed
  opening: u64,
}

/// Stands in for a panel closed while its window opened, until the window closes
struct Discarded;

impl Render for Discarded {
  fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
    div()
  }
}

pub struct PanelState {
  panels: HashMap<String, OpenPanel>,
  openings: u64,
  registry: HashMap<String, PanelData>,
  /// The panels open or opening, so views can follow them
  open: Entity<BTreeSet<String>>,
}

impl Global for PanelState {}

impl PanelState {
  pub fn init(cx: &mut App) {
    let open = cx.new(|_| BTreeSet::new());
    cx.set_global(PanelState {
      panels: HashMap::new(),
      openings: 0,
      registry: HashMap::new(),
      open,
    });
  }

  pub fn register<P: Panel>(&mut self) -> &mut Self {
    self.register_data(PanelData::new::<P>())
  }

  /// Registers a panel built at runtime, like a plugin's
  pub fn register_data(&mut self, data: PanelData) -> &mut Self {
    self.registry.insert(data.name.clone(), data);
    self
  }

  /// Forgets panel `name` and closes it when open
  pub fn unregister(name: &str, cx: &mut App) {
    cx.global_mut::<PanelState>().registry.remove(name);
    Self::close(name, cx).ok();
  }

  pub fn names(cx: &App) -> Vec<String> {
    let mut names: Vec<_> = cx.global::<PanelState>().registry.keys().cloned().collect();
    names.sort_unstable();
    names
  }

  pub(crate) fn toggle(
    data: PanelData,
    button_bounds: Bounds<Pixels>,
    bar_bounds: Bounds<Pixels>,
    placement: Placement,
    opener: EntityId,
    display_id: DisplayId,
    cx: &mut App,
  ) -> Result<()> {
    let align = Align::from_bounds(button_bounds, bar_bounds, data.width, placement, cx);
    Self::apply(
      data,
      align,
      placement,
      Some(display_id),
      Some(opener),
      true,
      cx,
    )
  }

  pub fn show(name: &str, toggle: bool, cx: &mut App) -> Result<()> {
    let data = cx
      .global::<PanelState>()
      .registry
      .get(name)
      .cloned()
      .with_context(|| format!("unknown panel: {name}"))?;
    let (display_id, bar) = Self::target_bar(cx).context("no bar to attach the panel to")?;

    let bar = bar.read(cx);
    let placement = bar.placement();

    let align = Align::from_bounds(bar.bounds(), bar.bounds(), data.width, placement, cx);
    Self::apply(data, align, placement, Some(display_id), None, toggle, cx)
  }

  /// Shows panel `name` at the bar widget `opener`, like a widget's own
  /// button does, closing it instead when `toggle` and it is open there.
  /// Without an opener, or one in no bar, at the bar as [`Self::show`] does.
  pub fn show_at(name: &str, opener: Option<EntityId>, toggle: bool, cx: &mut App) -> Result<()> {
    let data = cx
      .global::<PanelState>()
      .registry
      .get(name)
      .cloned()
      .with_context(|| format!("unknown panel: {name}"))?;
    let found = opener.and_then(|id| Some((id, BarState::bar_with_widget(id, cx)?)));
    let Some((widget_id, bar)) = found else {
      return Self::show(name, toggle, cx);
    };
    let bar = bar.read(cx);
    let placement = bar.placement();
    let bar_bounds = bar.bounds();
    let display_id = bar.display();
    let button_bounds = bar
      .widget_bounds(widget_id)
      .context("no bounds for this widget")?;
    let align = Align::from_bounds(button_bounds, bar_bounds, data.width, placement, cx);
    Self::apply(
      data,
      align,
      placement,
      Some(display_id),
      Some(widget_id),
      toggle,
      cx,
    )
  }

  /// Whether panel `name` is open or opening
  pub fn is_open(name: &str, cx: &App) -> bool {
    cx.global::<PanelState>().open.read(cx).contains(name)
  }

  /// The names of the open panels; notifies as panels open and close
  pub fn open_panels(cx: &App) -> Entity<BTreeSet<String>> {
    cx.global::<PanelState>().open.clone()
  }

  pub(crate) fn mark_open(name: &str, open: bool, cx: &mut App) {
    let Some(set) = cx.try_global::<PanelState>().map(|s| s.open.clone()) else {
      return;
    };
    set.update(cx, |set, cx| {
      let changed = match open {
        true => set.insert(name.to_string()),
        false => set.remove(name),
      };
      if changed {
        cx.notify();
      }
    });
  }

  fn target_bar(cx: &App) -> Option<(DisplayId, Entity<Bar>)> {
    let compositor = cx.compositor();
    let active = compositor.active_monitor(cx);
    let monitors = compositor.list_monitors(cx).iter().filter(|m| !m.disabled);

    std::iter::once(active)
      .chain(monitors)
      .filter_map(|m| display_id_for(&m.name, cx))
      .find_map(|display_id| {
        let bars = BarState::bars_on(display_id, cx);
        Some((display_id, bars.first()?.clone()))
      })
  }

  fn apply(
    data: PanelData,
    align: Align,
    placement: Placement,
    display_id: Option<DisplayId>,
    opener: Option<EntityId>,
    toggle: bool,
    cx: &mut App,
  ) -> Result<()> {
    // others still opening are forgotten, their windows close once open
    let panels = &mut cx.global_mut::<PanelState>().panels;
    panels.retain(|name, open| *name == data.name || open.view.is_some());
    let others: Vec<_> = panels
      .iter()
      .filter(|(name, _)| **name != data.name)
      .filter_map(|(_, open)| open.view.as_ref()?.upgrade())
      .collect();
    for panel in others {
      panel.update(cx, |panel, cx| panel.close(cx));
    }

    // still opening: it counts as open where it was asked for
    let panels = &mut cx.global_mut::<PanelState>().panels;
    if let Some(pending) = panels.get(&data.name).filter(|o| o.view.is_none()) {
      let same_place = pending.align == align && pending.display == display_id;
      let same_opener = opener.is_none() || pending.opener == opener;
      match decide(same_place, true, toggle, same_opener) {
        Action::Keep | Action::Reopen => Self::set_opener(&data.name, opener, cx),
        Action::Close => {
          panels.remove(&data.name);
        }
        Action::Replace => {
          panels.remove(&data.name);
          return Self::open_new(data, align, placement, display_id, opener, cx);
        }
      }
      return Ok(());
    }

    if let Some((display, panel)) = Self::get(&data.name, cx) {
      let (current, open) = panel.read_with(cx, |p, _| (p.align(), p.is_open()));
      let same_place = current == align && display == display_id;
      let same_opener =
        opener.is_none() || cx.global::<PanelState>().panels[&data.name].opener == opener;

      match decide(same_place, open, toggle, same_opener) {
        Action::Keep => {}
        Action::Close => panel.update(cx, |panel, cx| panel.close(cx)),
        Action::Reopen => panel.update(cx, |panel, cx| panel.open(cx)),
        Action::Replace => {
          panel.update(cx, |panel, cx| panel.close(cx));
          return Self::open_new(data, align, placement, display_id, opener, cx);
        }
      }
      Self::set_opener(&data.name, opener, cx);
      return Ok(());
    }

    Self::open_new(data, align, placement, display_id, opener, cx)
  }

  pub fn close(name: &str, cx: &mut App) -> Result<()> {
    if let Some((_, panel)) = Self::get(name, cx) {
      panel.update(cx, |panel, cx| panel.close(cx));
    }

    Ok(())
  }

  fn open_new(
    data: PanelData,
    align: Align,
    placement: Placement,
    display_id: Option<DisplayId>,
    opener: Option<EntityId>,
    cx: &mut App,
  ) -> Result<()> {
    let state = cx.global_mut::<PanelState>();
    state.openings += 1;
    let opening = state.openings;
    state.panels.insert(
      data.name.clone(),
      OpenPanel {
        display: display_id,
        align,
        opener,
        view: None,
        opening,
      },
    );
    let name = data.name.clone();
    let opened = cx.open_window(
      WindowOptions {
        inactive_frame_interval: None,
        ..layer_options(
          LayerShellOptions {
            anchor: Anchor::TOP | Anchor::LEFT | Anchor::RIGHT | Anchor::BOTTOM,
            exclusive_zone: None,
            exclusive_edge: None,
            margin: None,
            layer: Layer::Top,
            namespace: PANEL_NAME.to_string(),
            keyboard_interactivity: KeyboardInteractivity::OnDemand,
          },
          display_id,
          Size::default(),
        )
      },
      move |window, cx| {
        let wanted = |cx: &mut App| {
          cx.global_mut::<PanelState>()
            .panels
            .get_mut(&data.name)
            .filter(|o| o.opening == opening)
            .is_some()
        };
        if !wanted(cx) {
          return root(cx.new(|_| Discarded), window, cx);
        }
        let view = cx.new(|cx| BasePanel::new(&data, align, placement, display_id, window, cx));
        if let Some(open) = cx.global_mut::<PanelState>().panels.get_mut(&data.name) {
          open.view = Some(view.downgrade());
        }
        root(view, window, cx)
      },
    );
    cx.spawn(async move |cx| {
      let opened = opened.await;
      cx.update(|cx| {
        let panels = &mut cx.global_mut::<PanelState>().panels;
        let current = panels
          .get(&name)
          .is_some_and(|o| o.opening == opening && o.view.is_some());
        match opened {
          Ok(_) if current => {}
          Ok(handle) => {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
          }
          Err(e) => {
            error!("Failed to open the {name} panel: {e:#}");
            if panels.get(&name).is_some_and(|o| o.opening == opening) {
              panels.remove(&name);
            }
          }
        }
      });
    })
    .detach();
    Ok(())
  }

  fn get(name: &str, cx: &App) -> Option<(Option<DisplayId>, Entity<BasePanel>)> {
    let open = cx.global::<PanelState>().panels.get(name)?;
    Some((open.display, open.view.as_ref()?.upgrade()?))
  }

  fn set_opener(name: &str, opener: Option<EntityId>, cx: &mut App) {
    if let Some(open) = cx.global_mut::<PanelState>().panels.get_mut(name) {
      open.opener = opener;
    }
  }
}

/// What showing a panel does to its open window
#[derive(Debug, PartialEq, Clone, Copy)]
enum Action {
  Keep,
  Close,
  Reopen,
  /// Close it and open a new one in the new place
  Replace,
}

fn decide(same_place: bool, open: bool, toggle: bool, same_opener: bool) -> Action {
  match (same_place, open) {
    (true, true) if toggle && same_opener => Action::Close,
    (true, true) => Action::Keep,
    (true, false) => Action::Reopen,
    (false, _) => Action::Replace,
  }
}

pub trait WidgetPanelExt {
  fn toggle_panel<P: Panel>(&mut self, window: &Window) -> Result<()>;
}

impl<W: Widget> WidgetPanelExt for Context<'_, W> {
  fn toggle_panel<P: Panel>(&mut self, window: &Window) -> Result<()> {
    let widget_id = self.entity_id();
    let bar = BarState::get(window, self)
      .context("no bar in this window")?
      .read(self);
    let button_bounds = bar
      .widget_bounds(widget_id)
      .context("no bounds for this widget")?;

    PanelState::toggle(
      PanelData::new::<P>(),
      button_bounds,
      bar.bounds(),
      bar.placement(),
      widget_id,
      bar.display(),
      self,
    )
  }
}

pub trait AppPanelExt {
  fn panel(&mut self) -> &mut PanelState;
  fn close_panel<P: Panel>(&mut self) -> Result<()>;
  /// Opens `P` where panels open without a bar button, keeps it open if it is
  fn open_panel<P: Panel>(&mut self) -> Result<()>;
  /// Like [`Self::open_panel`], but closes `P` if it is open
  fn toggle_panel_app<P: Panel>(&mut self) -> Result<()>;
}

impl AppPanelExt for App {
  fn panel(&mut self) -> &mut PanelState {
    self.global_mut::<PanelState>()
  }

  fn close_panel<P: Panel>(&mut self) -> Result<()> {
    PanelState::close(P::NAME, self)
  }

  fn open_panel<P: Panel>(&mut self) -> Result<()> {
    PanelState::show(P::NAME, false, self)
  }

  fn toggle_panel_app<P: Panel>(&mut self) -> Result<()> {
    PanelState::show(P::NAME, true, self)
  }
}

#[cfg(test)]
mod tests {
  use std::{cell::Cell, rc::Rc};

  use gpui_kit::{TestAppContext, px};

  use super::*;
  use crate::{
    bar::BarExt,
    test_support::{self, PanelA, PanelB, draw_all, windows},
  };

  #[test]
  fn decide_covers_every_case() {
    for same_place in [true, false] {
      for open in [true, false] {
        for toggle in [true, false] {
          for same_opener in [true, false] {
            let expected = match (same_place, open) {
              (false, _) => Action::Replace,
              (true, false) => Action::Reopen,
              (true, true) if toggle && same_opener => Action::Close,
              (true, true) => Action::Keep,
            };
            assert_eq!(
              decide(same_place, open, toggle, same_opener),
              expected,
              "{same_place} {open} {toggle} {same_opener}"
            );
          }
        }
      }
    }
  }

  fn setup(cx: &mut TestAppContext) {
    test_support::setup(cx);
    test_support::no_animations(cx);
    cx.update(|cx| {
      cx.panel().register::<PanelA>().register::<PanelB>();
    });
  }

  fn apply<P: Panel>(
    align: Align,
    opener: Option<EntityId>,
    toggle: bool,
    cx: &mut TestAppContext,
  ) {
    cx.update(|cx| {
      PanelState::apply(
        PanelData::new::<P>(),
        align,
        Placement::Top,
        None,
        opener,
        toggle,
        cx,
      )
      .unwrap()
    });
    cx.run_until_parked();
  }

  fn panel(name: &str, cx: &mut TestAppContext) -> Option<Entity<BasePanel>> {
    cx.update(|cx| PanelState::get(name, cx).map(|(_, p)| p))
  }

  fn is_open(name: &str, cx: &mut TestAppContext) -> bool {
    panel(name, cx).is_some_and(|p| cx.update(|cx| p.read(cx).is_open()))
  }

  fn opener(name: &str, cx: &mut TestAppContext) -> Option<EntityId> {
    cx.update(|cx| cx.global::<PanelState>().panels[name].opener)
  }

  fn entity_id(cx: &mut TestAppContext) -> EntityId {
    cx.update(|cx| cx.new(|_| ()).entity_id())
  }

  #[gpui_kit::test]
  fn names_are_sorted(cx: &mut TestAppContext) {
    setup(cx);
    cx.update(|cx| assert_eq!(PanelState::names(cx), ["panel_a", "panel_b"]));
  }

  #[gpui_kit::test]
  fn toggle_from_the_same_opener_closes(cx: &mut TestAppContext) {
    setup(cx);
    let button = entity_id(cx);
    let before = windows(cx);
    apply::<PanelA>(Align::Left, Some(button), true, cx);
    assert!(is_open("panel_a", cx));
    assert!(windows(cx) > before);
    assert_eq!(opener("panel_a", cx), Some(button));

    apply::<PanelA>(Align::Left, Some(button), true, cx);
    assert!(!is_open("panel_a", cx));
    // closed panels go away after their last frame
    draw_all(cx);
    draw_all(cx);
    assert!(panel("panel_a", cx).is_none());
    assert_eq!(windows(cx), before);
  }

  #[gpui_kit::test]
  fn another_opener_takes_the_panel_over(cx: &mut TestAppContext) {
    setup(cx);
    let (a, b) = (entity_id(cx), entity_id(cx));
    apply::<PanelA>(Align::Left, Some(a), true, cx);
    let first = panel("panel_a", cx).unwrap();
    apply::<PanelA>(Align::Left, Some(b), true, cx);
    assert!(is_open("panel_a", cx));
    assert_eq!(opener("panel_a", cx), Some(b));
    assert_eq!(panel("panel_a", cx).unwrap(), first);
  }

  #[gpui_kit::test]
  fn show_keeps_an_open_panel_and_toggle_without_opener_closes(cx: &mut TestAppContext) {
    setup(cx);
    apply::<PanelA>(Align::Left, None, false, cx);
    apply::<PanelA>(Align::Left, None, false, cx);
    assert!(is_open("panel_a", cx));
    apply::<PanelA>(Align::Left, None, true, cx);
    assert!(!is_open("panel_a", cx));
  }

  #[gpui_kit::test]
  fn a_closing_panel_reopens_in_place(cx: &mut TestAppContext) {
    setup(cx);
    apply::<PanelA>(Align::Right, None, false, cx);
    let first = panel("panel_a", cx).unwrap();
    cx.update(|cx| PanelState::close("panel_a", cx).unwrap());
    assert!(!is_open("panel_a", cx));
    apply::<PanelA>(Align::Right, None, false, cx);
    assert!(is_open("panel_a", cx));
    assert_eq!(panel("panel_a", cx).unwrap(), first);
  }

  #[gpui_kit::test]
  fn a_new_place_replaces_the_window(cx: &mut TestAppContext) {
    setup(cx);
    apply::<PanelA>(Align::Left, None, false, cx);
    let first = panel("panel_a", cx).unwrap();
    apply::<PanelA>(Align::Relative(300.), None, false, cx);
    let second = panel("panel_a", cx).unwrap();
    assert_ne!(first, second);
    cx.update(|cx| {
      assert!(!first.read(cx).is_open());
      assert!(second.read(cx).is_open());
      assert!(second.read(cx).align() == Align::Relative(300.));
    });
  }

  #[gpui_kit::test]
  fn opening_one_panel_closes_the_others(cx: &mut TestAppContext) {
    setup(cx);
    apply::<PanelA>(Align::Left, None, false, cx);
    apply::<PanelB>(Align::Left, None, false, cx);
    assert!(!is_open("panel_a", cx));
    assert!(is_open("panel_b", cx));
    cx.update(|cx| cx.close_panel::<PanelB>().unwrap());
    assert!(!is_open("panel_b", cx));
  }

  #[gpui_kit::test]
  fn panels_render_on_every_side(cx: &mut TestAppContext) {
    setup(cx);
    for (placement, align) in [
      (Placement::Top, Align::Left),
      (Placement::Bottom, Align::Right),
      (Placement::Left, Align::Relative(300.)),
      (Placement::Right, Align::Right),
    ] {
      cx.update(|cx| {
        PanelState::apply(
          PanelData::new::<PanelA>(),
          align,
          placement,
          None,
          None,
          false,
          cx,
        )
        .unwrap()
      });
      draw_all(cx);
      cx.update(|cx| PanelState::close("panel_a", cx).unwrap());
      draw_all(cx);
      draw_all(cx);
    }
  }

  #[gpui_kit::test]
  fn runtime_panels_register_and_unregister(cx: &mut TestAppContext) {
    setup(cx);
    let data = PanelData::from_fn("plugin:p", 123., 45., |window, cx| {
      cx.new(|cx| PanelA::init(window, cx)).into()
    });
    assert_eq!((data.width, data.height), (123., 45.));
    cx.update(|cx| {
      cx.panel().register_data(data.clone());
      assert!(PanelState::names(cx).contains(&"plugin:p".to_string()));
      PanelState::apply(data, Align::Left, Placement::Top, None, None, false, cx).unwrap();
    });
    cx.run_until_parked();
    assert!(is_open("plugin:p", cx));
    cx.update(|cx| PanelState::unregister("plugin:p", cx));
    assert!(!is_open("plugin:p", cx));
    cx.update(|cx| {
      assert!(!PanelState::names(cx).contains(&"plugin:p".to_string()));
      let err = PanelState::show("plugin:p", true, cx).unwrap_err();
      assert!(err.to_string().contains("unknown panel"));
    });
  }

  #[gpui_kit::test]
  fn show_needs_a_known_panel_and_a_bar(cx: &mut TestAppContext) {
    setup(cx);
    cx.update(|cx| {
      let err = PanelState::show("nope", true, cx).unwrap_err();
      assert!(err.to_string().contains("unknown panel"));
      // the fake compositor's monitor has no display, so no bar either
      let err = PanelState::show("panel_a", true, cx).unwrap_err();
      assert!(err.to_string().contains("no bar"));
      assert!(PanelState::close("nope", cx).is_ok());
    });
  }

  #[gpui_kit::test]
  fn a_bar_button_toggles_its_panel(cx: &mut TestAppContext) {
    setup(cx);
    cx.update(|cx| {
      cx.bar_mut().register::<test_support::Toggle>();
    });
    let config = corona_config::bar::BarConfig {
      start: vec![],
      center: vec![corona_config::bar::WidgetConfig::Widget(
        corona_config::bar::WidgetEntry {
          widget_type: "toggle".into(),
          options: None,
        },
      )],
      end: vec![],
      ..Default::default()
    };
    let opening = cx.update(|cx| {
      let display = cx.displays()[0].id();
      BarState::create(cx, config, display)
    });
    let handle = cx.foreground_executor().block_test(opening).unwrap();
    cx.simulate_window_resize(handle, gpui_kit::size(px(1000.), px(40.)));
    draw_all(cx);
    let toggle = |cx: &mut TestAppContext| {
      cx.update_window(handle, |_, window, cx| {
        let bar = BarState::get(window, cx).unwrap();
        let view = bar.read(cx).sections()[1][0][0].clone();
        let widget = view.downcast::<test_support::Toggle>().unwrap();
        widget.update(cx, |_, cx| cx.toggle_panel::<PanelA>(window))
      })
      .unwrap()
      .unwrap();
      cx.run_until_parked();
    };
    toggle(cx);
    assert!(is_open("panel_a", cx));
    // a centered button keeps the panel under it
    let align = panel("panel_a", cx).map(|p| cx.update(|cx| p.read(cx).align()));
    assert!(matches!(align, Some(Align::Relative(_))));
    toggle(cx);
    assert!(!is_open("panel_a", cx));
  }

  #[gpui_kit::test]
  fn toggles_a_named_panel_at_a_widget(cx: &mut TestAppContext) {
    setup(cx);
    cx.update(|cx| {
      cx.bar_mut().register::<test_support::Toggle>();
    });
    let config = corona_config::bar::BarConfig {
      start: vec![],
      center: vec![corona_config::bar::WidgetConfig::Widget(
        corona_config::bar::WidgetEntry {
          widget_type: "toggle".into(),
          options: None,
        },
      )],
      end: vec![],
      ..Default::default()
    };
    let opening = cx.update(|cx| {
      let display = cx.displays()[0].id();
      BarState::create(cx, config, display)
    });
    let handle = cx.foreground_executor().block_test(opening).unwrap();
    cx.simulate_window_resize(handle, gpui_kit::size(px(1000.), px(40.)));
    draw_all(cx);
    let widget = cx
      .update_window(handle, |_, window, cx| {
        let bar = BarState::get(window, cx).unwrap();
        bar.read(cx).sections()[1][0][0].entity_id()
      })
      .unwrap();

    cx.update(|cx| {
      assert_eq!(
        BarState::widget_place(widget, cx),
        Some((Placement::Top, false))
      );
      let other = cx.new(|_| ()).entity_id();
      assert_eq!(BarState::widget_place(other, cx), None);
      assert!(!PanelState::is_open("panel_a", cx));
    });
    let changes = Rc::new(Cell::new(0));
    let _watch = cx.update(|cx| {
      let changes = changes.clone();
      cx.observe(&PanelState::open_panels(cx), move |_, _| {
        changes.set(changes.get() + 1)
      })
    });

    cx.update(|cx| PanelState::show_at("panel_a", Some(widget), true, cx))
      .unwrap();
    cx.run_until_parked();
    assert!(is_open("panel_a", cx));
    assert!(cx.update(|cx| PanelState::is_open("panel_a", cx)));
    assert_eq!(changes.get(), 1);
    assert_eq!(opener("panel_a", cx), Some(widget));
    // opening what is open keeps it open
    cx.update(|cx| PanelState::show_at("panel_a", Some(widget), false, cx))
      .unwrap();
    cx.run_until_parked();
    assert!(is_open("panel_a", cx));
    assert_eq!(changes.get(), 1);
    let align = panel("panel_a", cx).map(|p| cx.update(|cx| p.read(cx).align()));
    assert!(matches!(align, Some(Align::Relative(_))));
    cx.update(|cx| PanelState::show_at("panel_a", Some(widget), true, cx))
      .unwrap();
    cx.run_until_parked();
    assert!(!is_open("panel_a", cx));
    assert!(!cx.update(|cx| PanelState::is_open("panel_a", cx)));
    assert_eq!(changes.get(), 2);

    cx.update(|cx| {
      let err = PanelState::show_at("nope", Some(widget), true, cx).unwrap_err();
      assert!(err.to_string().contains("unknown panel"));
      // no widget: falls back to the bar of the active monitor, which the
      // fake compositor does not have
      let err = PanelState::show_at("panel_a", None, true, cx).unwrap_err();
      assert!(err.to_string().contains("no bar"));
    });
  }

  #[gpui_kit::test]
  fn toggle_panel_needs_a_bar_window(cx: &mut TestAppContext) {
    setup(cx);
    let handle = test_support::plain_window(cx);
    let result = cx
      .update_window(handle, |_, window, cx| {
        let widget = cx.new(|_| test_support::Toggle { danger: false });
        widget.update(cx, |_, cx| cx.toggle_panel::<PanelA>(window))
      })
      .unwrap();
    assert!(result.unwrap_err().to_string().contains("no bar"));
  }
}
