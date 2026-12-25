//! A `FrameView` of RAM pixels changing size, drawn by the real Wayland platform
//! into a fake compositor that records what reaches its subsurface.
//!
//! Hyprland takes a new `wp_viewport` destination only along with a buffer, so
//! every commit that resizes the subsurface has to attach its buffer again.
//! Draws with lavapipe, Mesa's software Vulkan, so it needs no GPU.

use std::{
  sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
  },
  thread,
  time::Duration,
};

use corona_capture::{FrameView, shm_dmabuf};
use gpui_kit::{
  AppContext, Context, Dmabuf, IntoElement, ParentElement, Render, Styled, Window, WindowOptions,
  div, px,
};
use wayland_protocols::{
  wp::viewporter::server::{wp_viewport, wp_viewporter},
  xdg::shell::server::{xdg_surface, xdg_toplevel, xdg_wm_base},
};
use wayland_server::{
  Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, ListeningSocket, New,
  Resource,
  backend::{ClientData, ClientId, DisconnectReason},
  protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_output, wl_region, wl_seat, wl_shm, wl_shm_pool,
    wl_subcompositor, wl_subsurface, wl_surface,
  },
};

/// What one commit of a subsurface carried
#[derive(Clone, Copy, Debug)]
struct SubCommit {
  attached: bool,
  resized: bool,
}

#[derive(Default)]
struct Surface {
  subsurface: bool,
  attached: bool,
  destination: Option<(i32, i32)>,
  pending_destination: Option<(i32, i32)>,
  callbacks: Vec<wl_callback::WlCallback>,
  toplevel: Option<(xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel)>,
  configured: bool,
}

type SurfaceData = Mutex<Surface>;

#[derive(Clone, Default)]
struct Compositor {
  commits: Arc<Mutex<Vec<SubCommit>>>,
}

struct NoData;
impl ClientData for NoData {
  fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
}

/// Binds a global with `()` as its data
macro_rules! global {
  ($($interface:ty),*) => {$(
    impl GlobalDispatch<$interface, ()> for Compositor {
      fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<$interface>,
        _: &(),
        init: &mut DataInit<'_, Self>,
      ) {
        init.init(resource, ());
      }
    }
  )*};
}

/// Takes the requests of an interface without doing anything
macro_rules! ignore {
  ($($interface:ty),*) => {$(
    impl Dispatch<$interface, ()> for Compositor {
      fn request(
        _: &mut Self,
        _: &Client,
        _: &$interface,
        _: <$interface as Resource>::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
      ) {
      }
    }
  )*};
}

global!(
  wl_compositor::WlCompositor,
  wl_subcompositor::WlSubcompositor,
  wp_viewporter::WpViewporter,
  xdg_wm_base::XdgWmBase
);
ignore!(
  wl_region::WlRegion,
  wl_callback::WlCallback,
  wl_buffer::WlBuffer,
  wl_seat::WlSeat,
  wl_output::WlOutput,
  wl_subsurface::WlSubsurface,
  xdg_toplevel::XdgToplevel
);

impl GlobalDispatch<wl_shm::WlShm, ()> for Compositor {
  fn bind(
    _: &mut Self,
    _: &DisplayHandle,
    _: &Client,
    resource: New<wl_shm::WlShm>,
    _: &(),
    init: &mut DataInit<'_, Self>,
  ) {
    let shm = init.init(resource, ());
    shm.format(wl_shm::Format::Argb8888);
    shm.format(wl_shm::Format::Xrgb8888);
  }
}

impl GlobalDispatch<wl_seat::WlSeat, ()> for Compositor {
  fn bind(
    _: &mut Self,
    _: &DisplayHandle,
    _: &Client,
    resource: New<wl_seat::WlSeat>,
    _: &(),
    init: &mut DataInit<'_, Self>,
  ) {
    let seat = init.init(resource, ());
    seat.capabilities(wl_seat::Capability::empty());
  }
}

impl GlobalDispatch<wl_output::WlOutput, ()> for Compositor {
  fn bind(
    _: &mut Self,
    _: &DisplayHandle,
    _: &Client,
    resource: New<wl_output::WlOutput>,
    _: &(),
    init: &mut DataInit<'_, Self>,
  ) {
    let output = init.init(resource, ());
    output.geometry(
      0,
      0,
      600,
      340,
      wl_output::Subpixel::Unknown,
      "test".into(),
      "test".into(),
      wl_output::Transform::Normal,
    );
    output.mode(wl_output::Mode::Current, 1920, 1080, 60_000);
    if output.version() >= 2 {
      output.done();
    }
  }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for Compositor {
  fn request(
    _: &mut Self,
    _: &Client,
    _: &wl_compositor::WlCompositor,
    request: wl_compositor::Request,
    _: &(),
    _: &DisplayHandle,
    init: &mut DataInit<'_, Self>,
  ) {
    match request {
      wl_compositor::Request::CreateSurface { id } => {
        init.init(id, SurfaceData::default());
      }
      wl_compositor::Request::CreateRegion { id } => {
        init.init(id, ());
      }
      _ => {}
    }
  }
}

impl Dispatch<wl_surface::WlSurface, SurfaceData> for Compositor {
  fn request(
    state: &mut Self,
    _: &Client,
    _: &wl_surface::WlSurface,
    request: wl_surface::Request,
    data: &SurfaceData,
    _: &DisplayHandle,
    init: &mut DataInit<'_, Self>,
  ) {
    let mut surface = data.lock().unwrap();
    match request {
      wl_surface::Request::Attach { buffer, .. } => {
        surface.attached = true;
        // the pixels count as copied right away, as for any shm compositor
        if let Some(buffer) = buffer {
          buffer.release();
        }
      }
      wl_surface::Request::Frame { callback } => {
        let callback = init.init(callback, ());
        surface.callbacks.push(callback);
      }
      wl_surface::Request::Commit => {
        if surface.subsurface {
          let resized = surface.pending_destination.is_some()
            && surface.pending_destination != surface.destination;
          state.commits.lock().unwrap().push(SubCommit {
            attached: surface.attached,
            resized,
          });
        }
        if let Some(destination) = surface.pending_destination.take() {
          surface.destination = Some(destination);
        }
        surface.attached = false;
        for callback in surface.callbacks.drain(..) {
          callback.done(0);
        }
        if !surface.configured
          && let Some((xdg, toplevel)) = &surface.toplevel
        {
          toplevel.configure(400, 300, Vec::new());
          xdg.configure(1);
          surface.configured = true;
        }
      }
      _ => {}
    }
  }
}

impl Dispatch<wl_subcompositor::WlSubcompositor, ()> for Compositor {
  fn request(
    _: &mut Self,
    _: &Client,
    _: &wl_subcompositor::WlSubcompositor,
    request: wl_subcompositor::Request,
    _: &(),
    _: &DisplayHandle,
    init: &mut DataInit<'_, Self>,
  ) {
    if let wl_subcompositor::Request::GetSubsurface { id, surface, .. } = request {
      init.init(id, ());
      if let Some(data) = surface.data::<SurfaceData>() {
        data.lock().unwrap().subsurface = true;
      }
    }
  }
}

impl Dispatch<wp_viewporter::WpViewporter, ()> for Compositor {
  fn request(
    _: &mut Self,
    _: &Client,
    _: &wp_viewporter::WpViewporter,
    request: wp_viewporter::Request,
    _: &(),
    _: &DisplayHandle,
    init: &mut DataInit<'_, Self>,
  ) {
    if let wp_viewporter::Request::GetViewport { id, surface } = request {
      init.init(id, surface);
    }
  }
}

impl Dispatch<wp_viewport::WpViewport, wl_surface::WlSurface> for Compositor {
  fn request(
    _: &mut Self,
    _: &Client,
    _: &wp_viewport::WpViewport,
    request: wp_viewport::Request,
    surface: &wl_surface::WlSurface,
    _: &DisplayHandle,
    _: &mut DataInit<'_, Self>,
  ) {
    if let wp_viewport::Request::SetDestination { width, height } = request
      && let Some(data) = surface.data::<SurfaceData>()
    {
      data.lock().unwrap().pending_destination = Some((width, height));
    }
  }
}

impl Dispatch<wl_shm::WlShm, ()> for Compositor {
  fn request(
    _: &mut Self,
    _: &Client,
    _: &wl_shm::WlShm,
    request: wl_shm::Request,
    _: &(),
    _: &DisplayHandle,
    init: &mut DataInit<'_, Self>,
  ) {
    if let wl_shm::Request::CreatePool { id, .. } = request {
      init.init(id, ());
    }
  }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for Compositor {
  fn request(
    _: &mut Self,
    _: &Client,
    _: &wl_shm_pool::WlShmPool,
    request: wl_shm_pool::Request,
    _: &(),
    _: &DisplayHandle,
    init: &mut DataInit<'_, Self>,
  ) {
    if let wl_shm_pool::Request::CreateBuffer { id, .. } = request {
      init.init(id, ());
    }
  }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Compositor {
  fn request(
    _: &mut Self,
    _: &Client,
    _: &xdg_wm_base::XdgWmBase,
    request: xdg_wm_base::Request,
    _: &(),
    _: &DisplayHandle,
    init: &mut DataInit<'_, Self>,
  ) {
    if let xdg_wm_base::Request::GetXdgSurface { id, surface } = request {
      init.init(id, surface);
    }
  }
}

impl Dispatch<xdg_surface::XdgSurface, wl_surface::WlSurface> for Compositor {
  fn request(
    _: &mut Self,
    _: &Client,
    xdg: &xdg_surface::XdgSurface,
    request: xdg_surface::Request,
    surface: &wl_surface::WlSurface,
    _: &DisplayHandle,
    init: &mut DataInit<'_, Self>,
  ) {
    if let xdg_surface::Request::GetToplevel { id } = request {
      let toplevel = init.init(id, ());
      if let Some(data) = surface.data::<SurfaceData>() {
        data.lock().unwrap().toplevel = Some((xdg.clone(), toplevel));
      }
    }
  }
}

/// Serves on its own socket, which `WAYLAND_DISPLAY` then names. Runs until the
/// test process ends
fn start(compositor: Compositor) -> tempfile::TempDir {
  let dir = tempfile::tempdir().unwrap();
  // the integration test is its own process, nothing else reads the environment
  unsafe {
    std::env::set_var("XDG_RUNTIME_DIR", dir.path());
    std::env::set_var("WAYLAND_DISPLAY", "wayland-test");
    std::env::remove_var("WAYLAND_SOCKET");
    std::env::remove_var("DISPLAY");
    // lavapipe: presents through wl_shm, which is all this compositor has
    std::env::set_var("VK_LOADER_DRIVERS_SELECT", "*lvp*");
  }
  let socket = ListeningSocket::bind("wayland-test").unwrap();
  let mut state = compositor;
  thread::spawn(move || {
    let mut display = Display::<Compositor>::new().unwrap();
    let handle = display.handle();
    handle.create_global::<Compositor, wl_compositor::WlCompositor, ()>(6, ());
    handle.create_global::<Compositor, wl_subcompositor::WlSubcompositor, ()>(1, ());
    handle.create_global::<Compositor, wp_viewporter::WpViewporter, ()>(1, ());
    handle.create_global::<Compositor, wl_shm::WlShm, ()>(1, ());
    handle.create_global::<Compositor, wl_seat::WlSeat, ()>(5, ());
    handle.create_global::<Compositor, wl_output::WlOutput, ()>(2, ());
    handle.create_global::<Compositor, xdg_wm_base::XdgWmBase, ()>(1, ());
    loop {
      if let Some(stream) = socket.accept().unwrap() {
        display
          .handle()
          .insert_client(stream, Arc::new(NoData))
          .unwrap();
      }
      display.dispatch_clients(&mut state).unwrap();
      display.flush_clients().ok();
      thread::sleep(Duration::from_millis(1));
    }
  });
  dir
}

const FRAMES: u32 = 30;

/// Grows its image by a few pixels each frame, then quits
struct Zoom {
  image: Arc<Dmabuf>,
  frame: u32,
}

impl Render for Zoom {
  fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
    self.frame += 1;
    match self.frame < FRAMES {
      true => window.request_animation_frame(),
      false => cx.quit(),
    }
    let grow = self.frame as f32 * 3.;
    div().size_full().child(
      FrameView::new(self.image.clone())
        .absolute()
        .left(px(20.))
        .top(px(20.))
        .w(px(100. + grow))
        .h(px(60. + grow)),
    )
  }
}

#[test]
fn a_resized_shm_surface_attaches_its_buffer_again() {
  let compositor = Compositor::default();
  let _dir = start(compositor.clone());
  let done = Arc::new(AtomicBool::new(false));
  let watched = done.clone();
  thread::spawn(move || {
    thread::sleep(Duration::from_secs(60));
    if !watched.load(Ordering::Relaxed) {
      eprintln!("no {FRAMES} frames within a minute");
      std::process::exit(1);
    }
  });

  let image = shm_dmabuf(4, 4, &[0x80; 4 * 4 * 4], true).unwrap();
  gpui_kit::application().run(move |cx| {
    let opening = cx.open_window(WindowOptions::default(), |_, cx| {
      cx.new(|_| Zoom { image, frame: 0 })
    });
    cx.spawn(async move |_| opening.await.unwrap()).detach();
  });
  done.store(true, Ordering::Relaxed);

  let commits = compositor.commits.lock().unwrap().clone();
  let resized = commits.iter().filter(|c| c.resized).count();
  assert!(
    resized >= 10,
    "only {resized} resizes reached the subsurface: {commits:?}"
  );
  assert!(
    commits.iter().all(|c| !c.resized || c.attached),
    "a resize came without its buffer: {commits:?}"
  );
}
