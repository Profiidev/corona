//! The settings window: every setting of the [`corona_config::Config`], on
//! pages like Noctalia's. Changes apply as they are made and are kept in the
//! settings file, over the user's config files. Each crate registers its own
//! pages; the bar's widgets register their option forms.

rust_i18n::i18n!("../../assets/locales", fallback = "en");

use std::collections::BTreeMap;

use anyhow::{Context as _, Result};
use corona_config::bar::BarConfig;
use corona_surface::{
  bar::Widget,
  control_center::{ControlCenter, Standalone},
  dashboard::{DashboardExt, DashboardPanel},
  panel::AppPanelExt,
};
use corona_utils::error::ErrorLogExt;
use gpui_kit::{
  AnyWindowHandle, App, AppContext, Bounds, Context, Entity, FocusHandle, Focusable, Global,
  InteractiveElement, IntoElement, ParentElement, Render, SharedString, Styled, TitlebarOptions,
  Window, WindowBounds, WindowDecorations, WindowOptions,
  assets::IconName,
  component::{
    Icon, Root,
    button::Button,
    group_box::GroupBoxVariant,
    setting::{SelectIndex, SettingField, SettingGroup, SettingItem, SettingPage, Settings},
  },
  px, size,
};
use rust_i18n::t;

pub use bar::{Form, Slot};

/// The [`SettingsPage`] `$name`, its page built by `$page`
#[macro_export]
macro_rules! settings_page {
  ($(#[$meta:meta])* $name:ident, $id:literal, $order:literal, |$cx:ident| $page:expr) => {
    $(#[$meta])*
    pub struct $name;

    impl $crate::SettingsPage for $name {
      const ID: &'static str = $id;
      const ORDER: i32 = $order;

      #[allow(unused_variables)]
      fn page($cx: &::gpui_kit::App) -> ::gpui_kit::component::setting::SettingPage {
        $page
      }
    }
  };
}

mod appearance;
pub mod bar;
pub mod cli;
pub mod commands;
pub mod pages;

const APP_NAME_SETTINGS: &str = "corona-settings";

/// A page of the settings window
pub trait SettingsPage: 'static {
  /// What `corona ipc settings open <page>` takes
  const ID: &'static str;
  /// Its place in the sidebar, lowest first
  const ORDER: i32;

  fn page(cx: &App) -> SettingPage;
}

struct PageEntry {
  id: &'static str,
  order: i32,
  page: fn(&App) -> SettingPage,
}

/// The options form of a bar widget type
#[derive(Clone, Copy)]
pub struct WidgetOptions {
  pub form: Form,
  /// The row's label when it says more than the widget's name
  pub label: Option<fn(&BarConfig, Slot) -> String>,
}

/// Items a crate adds to a group of another crate's page
struct GroupItems {
  page: &'static str,
  group: &'static str,
  order: i32,
  items: fn(&App) -> Vec<SettingItem>,
}

/// A group a crate adds to another crate's page, listed by [`shared_groups`]
struct GroupTitle {
  page: &'static str,
  group: &'static str,
  order: i32,
  title: fn() -> SharedString,
}

/// The settings pages, in sidebar order, and the bar widgets' option forms
#[derive(Default)]
pub struct SettingsRegistry {
  pages: Vec<PageEntry>,
  group_items: Vec<GroupItems>,
  groups: Vec<GroupTitle>,
  widget_options: BTreeMap<&'static str, WidgetOptions>,
  on_open: Option<fn(&mut App)>,
}

impl Global for SettingsRegistry {}

impl SettingsRegistry {
  pub fn register<P: SettingsPage>(&mut self) -> &mut Self {
    self.pages.retain(|p| p.id != P::ID);
    let at = self.pages.partition_point(|p| p.order <= P::ORDER);
    self.pages.insert(
      at,
      PageEntry {
        id: P::ID,
        order: P::ORDER,
        page: P::page,
      },
    );
    self
  }

  /// Adds `items` to the group `group` of page `page`, which the page builds with
  /// [`shared_items`] or a crate adds with [`Self::group`]; the lowest `order` comes first
  pub fn group_items(
    &mut self,
    page: &'static str,
    group: &'static str,
    order: i32,
    items: fn(&App) -> Vec<SettingItem>,
  ) -> &mut Self {
    let at = self.group_items.partition_point(|g| g.order <= order);
    self.group_items.insert(
      at,
      GroupItems {
        page,
        group,
        order,
        items,
      },
    );
    self
  }

  /// Adds the group `group` titled `title` to page `page`, which lists it with
  /// [`shared_groups`] while it has items; the lowest `order` comes first, and adding a
  /// group again keeps the first
  pub fn group(
    &mut self,
    page: &'static str,
    group: &'static str,
    order: i32,
    title: fn() -> SharedString,
  ) -> &mut Self {
    if !(self.groups.iter()).any(|g| g.page == page && g.group == group) {
      let at = self.groups.partition_point(|g| g.order <= order);
      self.groups.insert(
        at,
        GroupTitle {
          page,
          group,
          order,
          title,
        },
      );
    }
    self
  }

  /// The options form of widgets of type `W`
  pub fn widget_options<W: Widget>(&mut self, options: WidgetOptions) -> &mut Self {
    self.widget_options.insert(W::NAME, options);
    self
  }

  /// Runs before the window opens, like refreshing what the plugins page lists
  pub fn on_open(&mut self, on_open: fn(&mut App)) -> &mut Self {
    self.on_open = Some(on_open);
    self
  }

  /// The page ids, in sidebar order
  pub fn ids(&self) -> Vec<&'static str> {
    self.pages.iter().map(|p| p.id).collect()
  }

  pub fn widget_options_of(&self, widget_type: &str) -> Option<WidgetOptions> {
    self.widget_options.get(widget_type).copied()
  }

  /// Where `page` is in the sidebar, the first page when it is none, nothing when unknown
  fn index(&self, page: Option<&str>) -> Option<usize> {
    match page {
      None => Some(0),
      Some(p) => self.pages.iter().position(|e| e.id == p),
    }
  }
}

pub trait SettingsExt {
  fn settings(&self) -> &SettingsRegistry;
  fn settings_mut(&mut self) -> &mut SettingsRegistry;
  /// Shows the settings, on `P` when it opens
  fn open_settings<P: SettingsPage>(&mut self) -> Result<()>;
}

impl SettingsExt for App {
  fn settings(&self) -> &SettingsRegistry {
    static EMPTY: SettingsRegistry = SettingsRegistry {
      pages: Vec::new(),
      group_items: Vec::new(),
      groups: Vec::new(),
      widget_options: BTreeMap::new(),
      on_open: None,
    };
    self.try_global::<SettingsRegistry>().unwrap_or(&EMPTY)
  }

  fn settings_mut(&mut self) -> &mut SettingsRegistry {
    self.default_global::<SettingsRegistry>()
  }

  fn open_settings<P: SettingsPage>(&mut self) -> Result<()> {
    open(Some(P::ID), self)
  }
}

/// The bar and appearance pages and the settings commands
pub fn init(cx: &mut App) {
  cx.settings_mut()
    .register::<AppearanceSettings>()
    .register::<BarSettings>();
  pages::register(cx);
  commands::register_commands(cx);
  cx.dashboard_mut()
    .button(|_, cx| cx.new(|_| DashboardButton).into());
}

/// The dashboard's button that opens the settings
struct DashboardButton;

impl Render for DashboardButton {
  fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
    Button::new("settings")
      .icon(IconName::Settings)
      .cursor_pointer()
      .tooltip(t!("app.dashboard.settings"))
      .on_click(|_, _, cx| {
        // the dashboard is in the control center, or a panel of its own
        let _ = cx.close_panel::<ControlCenter>().log_err();
        let _ = cx.close_panel::<Standalone<DashboardPanel>>().log_err();
        let _ = open(None, cx).log_err();
      })
  }
}

settings_page!(AppearanceSettings, "appearance", 0, |cx| {
  appearance::page(cx)
});

settings_page!(BarSettings, "bar", 10, |cx| bar::page(cx));

/// A page with its title, icon and groups
pub fn page(
  title: impl Into<SharedString>,
  icon: IconName,
  groups: Vec<SettingGroup>,
) -> SettingPage {
  SettingPage::new(title)
    .icon(Icon::new(icon))
    .resettable(true)
    .groups(groups)
}

pub fn group(title: impl Into<SharedString>, items: Vec<SettingItem>) -> SettingGroup {
  SettingGroup::new().title(title).items(items)
}

/// The items crates added to the group `group` of page `page`
pub fn shared_items(page: &str, group: &str, cx: &App) -> Vec<SettingItem> {
  (cx.settings().group_items.iter())
    .filter(|g| g.page == page && g.group == group)
    .flat_map(|g| (g.items)(cx))
    .collect()
}

/// The groups crates added to page `page`, with their items, leaving out empty ones
pub fn shared_groups(page: &str, cx: &App) -> Vec<SettingGroup> {
  (cx.settings().groups.iter())
    .filter(|g| g.page == page)
    .filter_map(|g| {
      let items = shared_items(page, g.group, cx);
      (!items.is_empty()).then(|| self::group((g.title)(), items))
    })
    .collect()
}

pub fn item(
  title: impl Into<SharedString>,
  description: impl Into<String>,
  field: SettingField<impl Clone + PartialEq + Send + Sync + 'static>,
) -> SettingItem {
  SettingItem::new(title, field).description(description.into())
}

/// The settings view, its window `None` while it opens
#[derive(Default)]
struct OpenSettings(Option<(Option<AnyWindowHandle>, Entity<SettingsWindow>)>);

impl Global for OpenSettings {}

struct SettingsWindow {
  focus: FocusHandle,
  page: usize,
  /// Bumped when the page changes, as the widget only reads its page when created
  generation: usize,
}

impl Focusable for SettingsWindow {
  fn focus_handle(&self, _: &App) -> FocusHandle {
    self.focus.clone()
  }
}

impl Render for SettingsWindow {
  fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    let pages: Vec<_> = cx.settings().pages.iter().map(|p| p.page).collect();
    gpui_kit::div().track_focus(&self.focus).size_full().child(
      Settings::new(format!("corona-settings-{}", self.generation))
        .with_group_variant(GroupBoxVariant::Outline)
        .default_selected_index(SelectIndex {
          page_ix: self.page,
          group_ix: None,
        })
        .pages(pages.into_iter().map(|page| page(cx)).collect::<Vec<_>>()),
    )
  }
}

/// The settings window, while it is open
pub fn window(cx: &App) -> Option<AnyWindowHandle> {
  let handle = cx.try_global::<OpenSettings>()?.0.as_ref()?.0?;
  // gone once the user closed it
  cx.windows().contains(&handle).then_some(handle)
}

/// Shows the settings, on `page` when it opens.
pub fn open(page: Option<&str>, cx: &mut App) -> Result<()> {
  let index =
    (cx.settings().index(page)).with_context(|| format!("unknown settings page {page:?}"))?;
  let opening = cx
    .try_global::<OpenSettings>()
    .and_then(|o| o.0.as_ref())
    .is_some_and(|(handle, _)| handle.is_none());
  if let Some(handle) = window(cx).map(Some).or(opening.then_some(None)) {
    if page.is_some()
      && let Some((_, view)) = cx.global::<OpenSettings>().0.clone()
    {
      view.update(cx, |view, cx| {
        view.page = index;
        view.generation += 1;
        cx.notify();
      });
    }
    // one still opening activates once open
    return handle.map_or(Ok(()), |h| {
      h.update(cx, |_, window, _| window.activate_window())
    });
  }
  if let Some(on_open) = cx.settings().on_open {
    on_open(cx);
  }

  let options = WindowOptions {
    titlebar: Some(TitlebarOptions {
      title: Some(t!("app.settings.window_title").into()),
      ..Default::default()
    }),
    window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
      None,
      size(px(1000.), px(720.)),
      cx,
    ))),
    window_min_size: Some(size(px(640.), px(480.))),
    window_decorations: Some(WindowDecorations::Client),
    app_id: Some(APP_NAME_SETTINGS.to_string()),
    ..Default::default()
  };
  let view = cx.new(|cx| SettingsWindow {
    focus: cx.focus_handle(),
    page: index,
    generation: 0,
  });
  cx.set_global(OpenSettings(Some((None, view.clone()))));
  let opening = cx.open_window(options, {
    let view = view.clone();
    move |window, cx| {
      // so tab moves through the fields from the start
      window.focus(&view.read(cx).focus.clone(), cx);
      window.activate_window();
      cx.new(|cx| Root::new(view, window, cx))
    }
  });
  cx.spawn(async move |cx| {
    let opened = opening.await;
    cx.update(|cx| {
      let open = &mut cx.global_mut::<OpenSettings>().0;
      let wanted = open
        .as_ref()
        .is_some_and(|(handle, v)| handle.is_none() && *v == view);
      match opened {
        Ok(handle) if wanted => *open = Some((Some(handle.into()), view)),
        // closed while it opened
        Ok(handle) => {
          let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        Err(e) => {
          tracing::error!("Failed to open the settings: {e:#}");
          if wanted {
            *open = None;
          }
        }
      }
    });
  })
  .detach();
  Ok(())
}

pub fn close(cx: &mut App) {
  if let Some(handle) = window(cx) {
    let _ = handle.update(cx, |_, window, _| window.remove_window());
  } else if cx.has_global::<OpenSettings>() {
    // still opening: it closes once open
    cx.global_mut::<OpenSettings>().0 = None;
  }
}

pub fn toggle(page: Option<&str>, cx: &mut App) -> Result<()> {
  match window(cx) {
    Some(_) => {
      close(cx);
      Ok(())
    }
    None => open(page, cx),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use gpui_kit::{self as gpui, TestAppContext, test::TestWindowExt};

  #[gpui::test]
  fn shared_groups_follow_their_order(cx: &mut TestAppContext) {
    thread_local!(static CALLS: std::cell::RefCell<Vec<i32>> = Default::default());
    fn items<const N: i32>(_: &App) -> Vec<SettingItem> {
      CALLS.with(|c| c.borrow_mut().push(N));
      vec![SettingItem::new(
        "x",
        SettingField::render(|_, _, _| gpui_kit::div()),
      )]
    }
    cx.update(|cx| {
      cx.settings_mut()
        .group_items("system", "polling", 10, items::<10>)
        .group_items("system", "polling", 0, items::<0>)
        .group_items("system", "other", 5, items::<5>)
        .group("system", "polling", 0, || "Polling".into())
        .group("system", "none", 0, || "None".into());
      // the empty group is left out
      assert_eq!(shared_groups("system", cx).len(), 1);
    });
    assert_eq!(CALLS.with(|c| c.take()), [0, 10]);
  }

  struct Late;

  impl SettingsPage for Late {
    const ID: &'static str = "late";
    const ORDER: i32 = 5;

    fn page(_: &App) -> SettingPage {
      page("Late", IconName::Clock, vec![])
    }
  }

  fn setup(cx: &mut TestAppContext) {
    cx.update(|cx| {
      gpui_kit::init(cx);
      cx.set_global(corona_config::Config::default());
      corona_surface::bar::BarState::init(cx);
      init(cx);
    });
  }

  #[gpui::test]
  fn pages_follow_their_order(cx: &mut TestAppContext) {
    setup(cx);
    cx.update(|cx| {
      cx.settings_mut().register::<Late>();
      assert_eq!(
        cx.settings().ids(),
        [
          "appearance",
          "late",
          "bar",
          "wallpaper",
          "osd",
          "control_center",
          "system"
        ]
      );
      // registering again moves nothing
      cx.settings_mut().register::<Late>();
      assert_eq!(
        cx.settings().ids(),
        [
          "appearance",
          "late",
          "bar",
          "wallpaper",
          "osd",
          "control_center",
          "system"
        ]
      );
      let registry = cx.settings();
      assert_eq!(registry.index(None), Some(0));
      assert_eq!(registry.index(Some("nope")), None);
      assert_eq!(registry.index(Some("")), None);
      assert_eq!(registry.index(Some("bar")), Some(2));
    });
  }

  #[gpui::test]
  fn every_page_renders(cx: &mut TestAppContext) {
    setup(cx);
    for page in cx.update(|cx| cx.settings().ids()) {
      cx.update(|cx| open(Some(page), cx)).unwrap();
      cx.run_until_parked();
      let handle = cx.update(|cx| window(cx)).expect("settings open");
      cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
      cx.update(close);
      cx.run_until_parked();
      assert!(cx.update(|cx| window(cx)).is_none(), "{page}");
    }
  }

  #[gpui::test]
  fn toggle_opens_once(cx: &mut TestAppContext) {
    setup(cx);
    cx.update(|cx| toggle(None, cx)).unwrap();
    cx.run_until_parked();
    let first = cx.update(|cx| window(cx)).expect("opened");
    // opening again keeps the window
    cx.update(|cx| open(Some("bar"), cx)).unwrap();
    assert_eq!(cx.update(|cx| window(cx)), Some(first));
    // and moves it to the page (second, as no Late page here)
    let page = cx.update(|cx| {
      cx.global::<OpenSettings>()
        .0
        .clone()
        .unwrap()
        .1
        .read(cx)
        .page
    });
    assert_eq!(page, 1);
    cx.update(|cx| toggle(None, cx)).unwrap();
    cx.run_until_parked();
    assert!(cx.update(|cx| window(cx)).is_none());
    // closing a closed window is fine
    cx.update(close);
  }
}
