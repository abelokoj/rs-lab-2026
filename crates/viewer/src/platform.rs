//! Cross-platform desktop runtime (`winit` + `wgpu` + `accesskit_winit` + `arboard` + `rfd`).
//!
//! 100% safe Rust (`#![forbid(unsafe_code)]`): `wgpu::Instance::create_surface` takes
//! `Arc<winit::window::Window>`, `accesskit_winit::Adapter` is initialized while the window is
//! still invisible before showing it, and `arboard::Clipboard` is dropped cleanly before exiting
//! the event loop.

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use accesskit_winit::{
    Adapter as AccessKitAdapter, Event as AccessKitEvent, WindowEvent as AccessKitWindowEvent,
};
use arboard::Clipboard;
use rfd::FileDialog;
use rupdf_core::Point;
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Fullscreen, Window, WindowId};

use crate::a11y::AccessibilityTreeBuilder;
use crate::actions::{CursorKind, FullscreenState, PlatformCommand, PointerButton, PointerEvent};
use crate::cli::ViewerConfig;
use crate::error::ViewerError;
use crate::keymap::{KeyChord, KeyCode, Modifiers};
use crate::tabs::{ModalDialog, ViewerApp};
use crate::tiles::AsyncTileWorker;
use crate::ui::{Framebuffer, UiCompositor, UiLayout, dispatch_chrome_click};

/// Fullscreen triangle shader presenting the RGBA8 software-composited viewer framebuffer.
const PRESENT_WGSL: &str = r"
struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 3.0,  1.0),
    );
    var uvs = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 2.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(2.0, 0.0),
    );
    var out: VsOut;
    out.pos = vec4<f32>(positions[idx], 0.0, 1.0);
    out.uv = uvs[idx];
    return out;
}

@group(0) @binding(0) var fb_tex: texture_2d<f32>;
@group(0) @binding(1) var fb_sampler: sampler;

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(fb_tex, fb_sampler, in.uv);
}
";

/// Custom event injected into the `winit` event loop.
#[derive(Debug)]
enum ViewerEvent {
    /// Accessibility activation, action request, or deactivation from `accesskit_winit`.
    AccessKit(AccessKitEvent),
    /// Asynchronous tile worker completed at least one tile, preview, or thumbnail.
    TileReady,
}

impl From<AccessKitEvent> for ViewerEvent {
    fn from(event: AccessKitEvent) -> Self {
        Self::AccessKit(event)
    }
}

/// Safe `wgpu` textured-quad presenter uploading the RGBA8 [`Framebuffer`] to the window surface.
struct WgpuPresenter {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    upload_format: wgpu::TextureFormat,
    fb_texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    tex_size: (u32, u32),
}

impl WgpuPresenter {
    fn new(window: Arc<Window>) -> Result<Self, ViewerError> {
        let size = window.inner_size();
        let width = size.width.max(1);
        let height = size.height.max(1);

        let instance = wgpu::Instance::default();
        let surface = instance.create_surface(window).map_err(|err| {
            ViewerError::Platform(format!("failed to create wgpu surface: {err}"))
        })?;

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            ..wgpu::RequestAdapterOptions::default()
        }))
        .map_err(|err| ViewerError::Platform(format!("no compatible GPU adapter: {err}")))?;

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("rupdf-viewer-device"),
            ..wgpu::DeviceDescriptor::default()
        }))
        .map_err(|err| ViewerError::Platform(format!("failed to request GPU device: {err}")))?;

        let mut config = surface
            .get_default_config(&adapter, width, height)
            .ok_or_else(|| {
                ViewerError::Platform("surface is not supported by selected GPU adapter".to_owned())
            })?;
        config.present_mode = wgpu::PresentMode::Fifo;
        surface.configure(&device, &config);

        let upload_format = if config.format.is_srgb() {
            wgpu::TextureFormat::Rgba8UnormSrgb
        } else {
            wgpu::TextureFormat::Rgba8Unorm
        };

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rupdf-fb-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rupdf-present-layout"),
            bind_group_layouts: &[Some(&bind_group_layout)],
            immediate_size: 0,
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rupdf-present-shader"),
            source: wgpu::ShaderSource::Wgsl(PRESENT_WGSL.into()),
        });

        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rupdf-present-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("rupdf-fb-sampler"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Linear,
            ..wgpu::SamplerDescriptor::default()
        });

        let (fb_texture, bind_group) = create_fb_texture(
            &device,
            &bind_group_layout,
            &sampler,
            upload_format,
            width,
            height,
        );

        Ok(Self {
            surface,
            device,
            queue,
            config,
            pipeline,
            bind_group_layout,
            sampler,
            upload_format,
            fb_texture,
            bind_group,
            tex_size: (width, height),
        })
    }

    fn resize(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if self.config.width == w && self.config.height == h {
            return;
        }
        self.config.width = w;
        self.config.height = h;
        self.surface.configure(&self.device, &self.config);
        self.ensure_fb_texture(w, h);
    }

    fn ensure_fb_texture(&mut self, width: u32, height: u32) {
        if self.tex_size == (width, height) {
            return;
        }
        let (tex, bg) = create_fb_texture(
            &self.device,
            &self.bind_group_layout,
            &self.sampler,
            self.upload_format,
            width,
            height,
        );
        self.fb_texture = tex;
        self.bind_group = bg;
        self.tex_size = (width, height);
    }

    fn present(&mut self, fb: &Framebuffer) {
        let w = fb.width().max(1);
        let h = fb.height().max(1);
        self.ensure_fb_texture(w, h);

        self.queue.write_texture(
            self.fb_texture.as_image_copy(),
            fb.pixels(),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );

        let surface_texture = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex)
            | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Validation => return,
        };

        let view = surface_texture
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("rupdf-present-encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rupdf-present-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit(Some(encoder.finish()));
        self.queue.present(surface_texture);
    }
}

fn create_fb_texture(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
) -> (wgpu::Texture, wgpu::BindGroup) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rupdf-fb-texture"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("rupdf-fb-bg"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    });
    (texture, bind_group)
}

struct WindowHost {
    window: Arc<Window>,
    presenter: WgpuPresenter,
    a11y_adapter: AccessKitAdapter,
}

struct DesktopRunner {
    proxy: EventLoopProxy<ViewerEvent>,
    app: ViewerApp,
    compositor: UiCompositor,
    framebuffer: Framebuffer,
    last_layout: UiLayout,
    a11y_builder: AccessibilityTreeBuilder,
    clipboard: Option<Clipboard>,
    host: Option<WindowHost>,
    modifiers: ModifiersState,
    cursor_pos: Point,
    last_click: Option<(Instant, Point, u8)>,
    last_tick: Instant,
    should_exit: bool,
}

impl DesktopRunner {
    fn new(proxy: EventLoopProxy<ViewerEvent>, mut app: ViewerApp) -> Self {
        let tile_proxy = proxy.clone();
        if let Ok(worker) = AsyncTileWorker::spawn(Some(Arc::new(move || {
            let _ = tile_proxy.send_event(ViewerEvent::TileReady);
        }))) {
            app.attach_tile_worker(worker);
        }
        let http_proxy = proxy.clone();
        app.attach_http_notifier(Arc::new(move || {
            let _ = http_proxy.send_event(ViewerEvent::TileReady);
        }));
        let clipboard = Clipboard::new().ok();
        let (w, h) = app.window_size;
        Self {
            proxy,
            app,
            compositor: UiCompositor::new(),
            framebuffer: Framebuffer::new(w, h),
            last_layout: UiLayout::default(),
            a11y_builder: AccessibilityTreeBuilder::new(),
            clipboard,
            host: None,
            modifiers: ModifiersState::empty(),
            cursor_pos: Point::new(0.0, 0.0),
            last_click: None,
            last_tick: Instant::now(),
            should_exit: false,
        }
    }

    fn execute_commands(&mut self, event_loop: &ActiveEventLoop, commands: Vec<PlatformCommand>) {
        let mut need_redraw = false;
        let mut need_a11y = false;

        for cmd in commands {
            match cmd {
                PlatformCommand::Exit => {
                    self.should_exit = true;
                    // Drop clipboard cleanly before exiting winit event loop per `arboard` docs.
                    self.clipboard = None;
                    event_loop.exit();
                    return;
                }
                PlatformCommand::CopyClipboard(text) => {
                    if let Some(cb) = &mut self.clipboard {
                        let _ = cb.set_text(text);
                    }
                }
                PlatformCommand::SetWindowTitle(title) => {
                    if let Some(host) = &self.host {
                        host.window.set_title(&title);
                    }
                }
                PlatformCommand::SetFullscreen(state) => {
                    if let Some(host) = &self.host {
                        let fs = match state {
                            FullscreenState::Windowed => None,
                            FullscreenState::Borderless => Some(Fullscreen::Borderless(None)),
                        };
                        host.window.set_fullscreen(fs);
                    }
                }
                PlatformCommand::ResizeWindow { width, height } => {
                    if let Some(host) = &self.host {
                        let _ = host
                            .window
                            .request_inner_size(LogicalSize::new(width, height));
                    }
                }
                PlatformCommand::SetCursor(cursor) => {
                    if let Some(host) = &self.host {
                        let icon = match cursor {
                            CursorKind::Default => CursorIcon::Default,
                            CursorKind::Pointer => CursorIcon::Pointer,
                            CursorKind::Text => CursorIcon::Text,
                            CursorKind::Grabbing => CursorIcon::Grabbing,
                            CursorKind::Crosshair => CursorIcon::Crosshair,
                        };
                        host.window.set_cursor(icon);
                    }
                }
                PlatformCommand::PromptOpenFile => {
                    let dialog = FileDialog::new().set_title("Open Document").add_filter(
                        "Documents",
                        &[
                            "pdf", "epub", "xps", "oxps", "cbz", "cbr", "cb7", "cbt", "svg",
                            "html", "htm", "md", "txt", "docx", "xlsx", "pptx", "odt", "ods",
                            "odp", "png", "jpg", "jpeg", "webp", "tif", "tiff", "gif",
                        ],
                    );
                    if let Some(path) = dialog.pick_file() {
                        match self.app.open_local(path, None) {
                            Ok(_) => {
                                if let Some(host) = &self.host {
                                    host.window.set_title(&self.app.window_title());
                                }
                                need_a11y = true;
                                need_redraw = true;
                            }
                            Err(err) => {
                                self.app.announce(format!("Open failed: {err}"));
                                need_redraw = true;
                            }
                        }
                    }
                }
                PlatformCommand::PromptSaveAs { suggested_name } => {
                    let dialog = FileDialog::new()
                        .set_title("Save PDF As")
                        .set_file_name(&suggested_name)
                        .add_filter("PDF Document", &["pdf"]);
                    if let Some(path) = dialog.save_file() {
                        match self.app.save_active_tab_as(&path) {
                            Ok(follow_up) => {
                                self.execute_commands(event_loop, follow_up);
                                if self.should_exit {
                                    return;
                                }
                            }
                            Err(err) => {
                                self.app.announce(format!("Save failed: {err}"));
                            }
                        }
                        need_redraw = true;
                    }
                }
                PlatformCommand::PromptPkcs12File => {
                    let dialog = FileDialog::new()
                        .set_title("Select PKCS#12 Signing Certificate")
                        .add_filter("PKCS#12 Certificate", &["p12", "pfx"]);
                    if let Some(path) = dialog.pick_file() {
                        self.app.modal = Some(ModalDialog::Pkcs12PasswordPrompt {
                            path,
                            input: String::new(),
                            error: None,
                        });
                        need_a11y = true;
                        need_redraw = true;
                    }
                }
                PlatformCommand::OpenExternalUri(uri) => {
                    open_external_uri_safely(&uri);
                }
                PlatformCommand::OpenLocalFile(path) => {
                    if let Err(err) = self.app.open_local(path, None) {
                        self.app.announce(format!("Could not open file: {err}"));
                    }
                    need_a11y = true;
                    need_redraw = true;
                }
                PlatformCommand::PrintDocument => {
                    let spooler = crate::print_job::SystemCommandSpooler::in_memory_staging();
                    let cfg = crate::print_job::PrintJobConfig::new(self.app.window_title());
                    match self.app.print_active_tab(&cfg, &spooler) {
                        Ok(summary) => {
                            self.app.announce(format!(
                                "Prepared print job {} ({} page(s), {} bytes)",
                                summary.job_id, summary.pages_printed, summary.bytes_spooled
                            ));
                        }
                        Err(err) => self.app.announce(format!("Print failed: {err}")),
                    }
                    need_a11y = true;
                    need_redraw = true;
                }
                PlatformCommand::RefreshAccessibility => {
                    need_a11y = true;
                }
                PlatformCommand::RequestRedraw => {
                    need_redraw = true;
                }
            }
        }

        if need_a11y && let Some(host) = &mut self.host {
            let update = self.a11y_builder.build_tree(&mut self.app);
            host.a11y_adapter.update_if_active(|| update);
        }
        if need_redraw && let Some(host) = &self.host {
            host.window.request_redraw();
        }
    }

    fn compute_click_count(&mut self, pos: Point) -> u8 {
        let now = Instant::now();
        let count = match self.last_click {
            Some((prev_time, prev_pos, prev_count))
                if now.duration_since(prev_time) <= Duration::from_millis(400)
                    && (pos.x - prev_pos.x).abs() <= 6.0
                    && (pos.y - prev_pos.y).abs() <= 6.0 =>
            {
                prev_count.saturating_add(1).min(4)
            }
            _ => 1,
        };
        self.last_click = Some((now, pos, count));
        count
    }
}

impl ApplicationHandler<ViewerEvent> for DesktopRunner {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.host.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title(self.app.window_title())
            .with_inner_size(LogicalSize::new(
                self.app.window_size.0,
                self.app.window_size.1,
            ))
            // Required by `accesskit_winit`: create adapter while invisible, then show window.
            .with_visible(false);

        let Ok(raw_window) = event_loop.create_window(attrs) else {
            event_loop.exit();
            return;
        };
        let window = Arc::new(raw_window);
        let a11y_adapter =
            AccessKitAdapter::with_event_loop_proxy(event_loop, &window, self.proxy.clone());

        let presenter = match WgpuPresenter::new(Arc::clone(&window)) {
            Ok(p) => p,
            Err(err) => {
                eprintln!("rupdf-viewer GPU initialization failed: {err}");
                event_loop.exit();
                return;
            }
        };

        let size = window.inner_size();
        self.app.resize(size.width.max(1), size.height.max(1));
        self.app.set_display_scale(window.scale_factor() as f32);

        if self.app.fullscreen == FullscreenState::Borderless {
            window.set_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        window.set_visible(true);
        window.request_redraw();

        self.host = Some(WindowHost {
            window,
            presenter,
            a11y_adapter,
        });
        self.app.schedule_visible_tiles();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: ViewerEvent) {
        match event {
            ViewerEvent::TileReady => {
                let cmds = self.app.tick(0.0);
                self.execute_commands(event_loop, cmds);
            }
            ViewerEvent::AccessKit(ak_event) => match ak_event.window_event {
                AccessKitWindowEvent::InitialTreeRequested => {
                    if let Some(host) = &mut self.host {
                        let update = self.a11y_builder.build_tree(&mut self.app);
                        host.a11y_adapter.update_if_active(|| update);
                    }
                }
                AccessKitWindowEvent::ActionRequested(req) => {
                    let cmds = self.a11y_builder.handle_action_request(&mut self.app, &req);
                    self.execute_commands(event_loop, cmds);
                }
                AccessKitWindowEvent::AccessibilityDeactivated => {}
            },
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        if let Some(host) = &mut self.host {
            // Must forward to AccessKit before app handling.
            host.a11y_adapter.process_event(&host.window, &event);
        }

        match event {
            WindowEvent::CloseRequested => {
                let cmds = self.app.handle_action(crate::actions::Action::Quit, None);
                self.execute_commands(event_loop, cmds);
            }
            WindowEvent::Resized(size) => {
                let w = size.width.max(1);
                let h = size.height.max(1);
                self.app.resize(w, h);
                if let Some(host) = &mut self.host {
                    host.presenter.resize(w, h);
                    host.window.request_redraw();
                }
                self.app.schedule_visible_tiles();
            }
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.app.set_display_scale(scale_factor as f32);
                if let Some(host) = &self.host {
                    host.window.request_redraw();
                }
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.modifiers = mods.state();
            }
            WindowEvent::DroppedFile(path) => match self.app.open_local(path, None) {
                Ok(_) => {
                    let cmds = vec![
                        PlatformCommand::SetWindowTitle(self.app.window_title()),
                        PlatformCommand::RefreshAccessibility,
                        PlatformCommand::RequestRedraw,
                    ];
                    self.execute_commands(event_loop, cmds);
                }
                Err(err) => {
                    self.app.announce(format!("Drop open failed: {err}"));
                    if let Some(host) = &self.host {
                        host.window.request_redraw();
                    }
                }
            },
            WindowEvent::CursorMoved { position, .. } => {
                let pos = Point::new(position.x as f32, position.y as f32);
                self.cursor_pos = pos;
                let cmds = self.app.handle_canvas_pointer(PointerEvent::Move { pos });
                self.execute_commands(event_loop, cmds);
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let btn = match button {
                    MouseButton::Left => PointerButton::Left,
                    MouseButton::Middle => PointerButton::Middle,
                    MouseButton::Right => PointerButton::Right,
                    _ => return,
                };
                let pos = self.cursor_pos;
                let cmds = match state {
                    ElementState::Pressed => {
                        if btn == PointerButton::Left
                            && let Some(chrome_cmds) =
                                dispatch_chrome_click(&mut self.app, &self.last_layout, pos)
                        {
                            chrome_cmds
                        } else {
                            let click_count = self.compute_click_count(pos);
                            self.app.handle_canvas_pointer(PointerEvent::Down {
                                button: btn,
                                pos,
                                click_count,
                            })
                        }
                    }
                    ElementState::Released => self
                        .app
                        .handle_canvas_pointer(PointerEvent::Up { button: btn, pos }),
                };
                self.execute_commands(event_loop, cmds);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x, y),
                    MouseScrollDelta::PixelDelta(pos) => {
                        ((pos.x / 32.0) as f32, (pos.y / 32.0) as f32)
                    }
                };
                let cmds = self.app.handle_canvas_pointer(PointerEvent::Wheel {
                    dx,
                    dy,
                    pos: self.cursor_pos,
                    shift: self.modifiers.shift_key(),
                    ctrl: self.modifiers.control_key() || self.modifiers.super_key(),
                });
                self.execute_commands(event_loop, cmds);
            }
            WindowEvent::PinchGesture { delta, .. } => {
                let cmds = self.app.handle_canvas_pointer(PointerEvent::Pinch {
                    delta: delta as f32,
                    pos: self.cursor_pos,
                });
                self.execute_commands(event_loop, cmds);
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if event.state != ElementState::Pressed {
                    return;
                }
                let mods = Modifiers {
                    ctrl: self.modifiers.control_key() || self.modifiers.super_key(),
                    shift: self.modifiers.shift_key(),
                    alt: self.modifiers.alt_key(),
                };
                let mut cmds = Vec::new();
                let is_text_capture = self.app.modal.is_some()
                    || self.app.active_tab().is_some_and(|t| {
                        t.search.input_focused || t.forms.interaction.text_session().is_some()
                    })
                    || self.app.active_panel == Some(crate::actions::PanelKind::JsConsole);

                if let Some(chord) = winit_key_to_chord(&event.logical_key, mods) {
                    if is_text_capture
                        && !mods.ctrl
                        && !mods.alt
                        && matches!(chord.key, KeyCode::Char(_))
                    {
                        if let Some(text) = event.text.as_deref() {
                            cmds = self.app.handle_text_input(text);
                        }
                    } else {
                        cmds = self.app.handle_key_chord(chord);
                    }
                } else if is_text_capture
                    && !mods.ctrl
                    && !mods.alt
                    && let Some(text) = event.text.as_deref()
                {
                    cmds = self.app.handle_text_input(text);
                }
                self.execute_commands(event_loop, cmds);
            }
            WindowEvent::RedrawRequested => {
                self.last_layout = self.compositor.compose(&self.app, &mut self.framebuffer);
                if let Some(host) = &mut self.host {
                    host.presenter.present(&self.framebuffer);
                }
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.should_exit {
            self.clipboard = None;
            event_loop.exit();
            return;
        }
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;

        let cmds = self.app.tick(dt);
        if !cmds.is_empty() {
            self.execute_commands(event_loop, cmds);
        }

        if self.app.is_animating() || self.app.is_http_loading() {
            event_loop.set_control_flow(ControlFlow::WaitUntil(
                Instant::now() + Duration::from_millis(16),
            ));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

fn winit_key_to_chord(key: &Key, modifiers: Modifiers) -> Option<KeyChord> {
    let code = match key {
        Key::Named(named) => match named {
            NamedKey::F1 => KeyCode::F1,
            NamedKey::F11 => KeyCode::F11,
            NamedKey::F12 => KeyCode::F12,
            NamedKey::Escape => KeyCode::Escape,
            NamedKey::Space => KeyCode::Space,
            NamedKey::Backspace => KeyCode::Backspace,
            NamedKey::Delete => KeyCode::Delete,
            NamedKey::Enter => KeyCode::Enter,
            NamedKey::Tab => KeyCode::Tab,
            NamedKey::PageDown => KeyCode::PageDown,
            NamedKey::PageUp => KeyCode::PageUp,
            NamedKey::Home => KeyCode::Home,
            NamedKey::End => KeyCode::End,
            NamedKey::ArrowUp => KeyCode::Up,
            NamedKey::ArrowDown => KeyCode::Down,
            NamedKey::ArrowLeft => KeyCode::Left,
            NamedKey::ArrowRight => KeyCode::Right,
            _ => return None,
        },
        Key::Character(s) => {
            let mut chars = s.chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            KeyCode::Char(ch)
        }
        _ => return None,
    };
    Some(KeyChord {
        key: code,
        modifiers,
    })
}

/// Safely launches a user-confirmed external URI without invoking a command shell.
fn open_external_uri_safely(uri: &str) {
    let lower = uri.to_ascii_lowercase();
    let allowed = lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("mailto:");
    if !allowed {
        return;
    }
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", uri])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open").arg(uri).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = Command::new("xdg-open").arg(uri).spawn();
    }
}

/// Launches the cross-platform `winit` + `wgpu` + `AccessKit` desktop viewer event loop for
/// `config`.
///
/// # Errors
///
/// Returns [`ViewerError`] if startup target loading or event loop creation fails.
pub fn run_desktop(config: ViewerConfig) -> Result<(), ViewerError> {
    let mut app = ViewerApp::new(config);
    if let Err(err) = app.open_startup_targets() {
        app.announce(format!("Startup open error: {err}"));
    }

    let event_loop = EventLoop::<ViewerEvent>::with_user_event()
        .build()
        .map_err(|err| ViewerError::Platform(format!("failed to create event loop: {err}")))?;
    let proxy = event_loop.create_proxy();
    let mut runner = DesktopRunner::new(proxy, app);
    event_loop
        .run_app(&mut runner)
        .map_err(|err| ViewerError::Platform(format!("event loop exited with error: {err}")))
}
