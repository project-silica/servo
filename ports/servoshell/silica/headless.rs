/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native Silica headless window implementation (`--headless`, `-o`, `--webdriver`).

use std::cell::Cell;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use dpi::PhysicalSize;
use euclid::{Point2D, Scale, Size2D};
use log::{info, warn};
use raw_window_handle::{DisplayHandle, WindowHandle};
use servo::{
    DeviceIndependentIntRect, DeviceIndependentPixel, DeviceIntPoint, DeviceIntRect, DeviceIntSize,
    DevicePixel, RenderingContext, ScreenGeometry, SoftwareRenderingContext, WebView,
    WindowRenderingContext, convert_rect_to_css_pixel,
};
use silica_native::{ObjectType, grant_slot, inspect_slot};
use silica_pkg::app::SLOT_GPU;

use crate::prefs::ServoShellPreferences;
use crate::window::{MIN_WINDOW_INNER_SIZE, PlatformWindow, ServoShellWindow, ServoShellWindowId};

pub(crate) fn create_best_rendering_context(size: PhysicalSize<u32>) -> Rc<dyn RenderingContext> {
    let force_sw = std::env::var("SERVO_SOFTWARE_RENDER").as_deref() == Ok("1");
    let has_gpu = matches!(
        inspect_slot(grant_slot(SLOT_GPU as u64)),
        Some((ObjectType::Endpoint, _))
    );
    if !force_sw && has_gpu {
        // SAFETY: Silica's `surfman` backend opens `EGL_PLATFORM_SURFACELESS_MESA`
        // directly over `libEGL.so.1` and does not dereference raw DRM FDs.
        let display = unsafe {
            DisplayHandle::borrow_raw(raw_window_handle::RawDisplayHandle::Drm(
                raw_window_handle::DrmDisplayHandle::new(0),
            ))
        };
        let window = unsafe {
            WindowHandle::borrow_raw(raw_window_handle::RawWindowHandle::Drm(
                raw_window_handle::DrmWindowHandle::new(0),
            ))
        };
        match WindowRenderingContext::new(display, window, size) {
            Ok(ctx) => {
                info!("servoshell: initialized hardware GPU RenderingContext (Silica EGL/GLES 3.2)");
                return Rc::new(ctx);
            },
            Err(err) => {
                warn!("servoshell: hardware GPU RenderingContext failed ({err:?}); falling back to SWGL");
            },
        }
    }
    let sw = SoftwareRenderingContext::new(size)
        .expect("Failed to create SWGL SoftwareRenderingContext");
    info!("servoshell: initialized SWGL SoftwareRenderingContext");
    Rc::new(sw)
}

pub(crate) struct SilicaHeadlessWindow {
    id: ServoShellWindowId,
    fullscreen: Cell<bool>,
    device_pixel_ratio_override: Option<Scale<f32, DeviceIndependentPixel, DevicePixel>>,
    inner_size: Cell<DeviceIntSize>,
    screen_size: Size2D<i32, DevicePixel>,
    window_position: Cell<Point2D<i32, DevicePixel>>,
    rendering_context: Rc<dyn RenderingContext>,
}

impl SilicaHeadlessWindow {
    pub(crate) fn new(prefs: &ServoShellPreferences) -> Rc<Self> {
        let size = prefs.initial_window_size;
        let dpr_override = prefs.device_pixel_ratio_override.map(Scale::new);
        let hidpi = dpr_override.unwrap_or_else(Scale::identity);
        let inner_size = (size.to_f32() * hidpi).to_i32();
        let physical_size = PhysicalSize::new(
            inner_size.width.max(1) as u32,
            inner_size.height.max(1) as u32,
        );
        let rendering_context = create_best_rendering_context(physical_size);

        let screen_size = prefs
            .screen_size_override
            .map_or(inner_size * 2, |s| (s.to_f32() * hidpi).to_i32());

        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Rc::new(Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed).into(),
            fullscreen: Cell::new(false),
            device_pixel_ratio_override: dpr_override,
            inner_size: Cell::new(inner_size),
            screen_size,
            window_position: Cell::new(Point2D::zero()),
            rendering_context,
        })
    }
}

impl PlatformWindow for SilicaHeadlessWindow {
    fn id(&self) -> ServoShellWindowId {
        self.id
    }

    fn screen_geometry(&self) -> ScreenGeometry {
        ScreenGeometry {
            size: self.screen_size,
            available_size: self.screen_size,
            window_rect: DeviceIntRect::from_origin_and_size(
                self.window_position.get(),
                self.inner_size.get(),
            ),
        }
    }

    fn device_hidpi_scale_factor(&self) -> Scale<f32, DeviceIndependentPixel, DevicePixel> {
        Scale::new(1.0)
    }

    fn hidpi_scale_factor(&self) -> Scale<f32, DeviceIndependentPixel, DevicePixel> {
        self.device_pixel_ratio_override
            .unwrap_or_else(|| self.device_hidpi_scale_factor())
    }

    fn get_fullscreen(&self) -> bool {
        self.fullscreen.get()
    }

    fn request_repaint(&self, window: &ServoShellWindow) {
        window.repaint_webviews();
    }

    fn request_resize(
        &self,
        webview: &WebView,
        new_outer_size: DeviceIntSize,
    ) -> Option<DeviceIntSize> {
        let clamped = new_outer_size.max(MIN_WINDOW_INNER_SIZE);
        self.inner_size.set(clamped);
        let phys = PhysicalSize::new(clamped.width as u32, clamped.height as u32);
        self.rendering_context.resize(phys);
        webview.resize(phys);
        Some(clamped)
    }

    fn set_position(&self, point: DeviceIntPoint) {
        self.window_position.set(point);
    }

    fn set_fullscreen(&self, state: bool) {
        self.fullscreen.set(state);
    }

    fn rendering_context(&self) -> Rc<dyn RenderingContext> {
        self.rendering_context.clone()
    }

    fn window_rect(&self) -> DeviceIndependentIntRect {
        convert_rect_to_css_pixel(
            DeviceIntRect::from_origin_and_size(self.window_position.get(), self.inner_size.get()),
            self.hidpi_scale_factor(),
        )
    }
}
