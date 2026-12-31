//! Droidloom's own window: whether Android runs, with Start and Stop, its
//! apps with Open, and a page per app with how it may run. It talks to
//! droidloomd's control socket and, to start and stop the runtime, to
//! droidloomctl.

mod droidloom;
mod window;

use gpui::{
    App, Bounds, Focusable, KeyBinding, TitlebarOptions, WindowBackgroundAppearance, WindowBounds,
    WindowOptions, prelude::*, px, size,
};
use gpui_platform::application;

use crate::window::{Back, Droidloom};

/// The window's app ID, which its launcher entry names.
const APP_ID: &str = "org.droidloom.Droidloom";

/// Droidloom's window draws with GPUI's wgpu/Vulkan renderer. GPUI silently
/// falls back to its OpenGL backend when no Vulkan ICD is available, and that
/// backend does not render this UI correctly (missing glyphs, clipped text,
/// blank buttons and missing icons). Refuse to start instead of showing a
/// broken window; a Vulkan driver/ICD is a runtime requirement.
#[cfg(target_os = "linux")]
fn require_vulkan() -> Result<(), String> {
    use std::ffi::{CString, c_char, c_int, c_void};
    use std::ptr::{null, null_mut};

    const RTLD_NOW: c_int = 2;
    const RTLD_LOCAL: c_int = 0;

    #[repr(C)]
    struct VkApplicationInfo {
        s_type: u32,
        p_next: *const c_void,
        p_application_name: *const c_char,
        application_version: u32,
        p_engine_name: *const c_char,
        engine_version: u32,
        api_version: u32,
    }
    #[repr(C)]
    struct VkInstanceCreateInfo {
        s_type: u32,
        p_next: *const c_void,
        flags: u32,
        p_application_info: *const VkApplicationInfo,
        enabled_layer_count: u32,
        pp_enabled_layer_names: *const *const c_char,
        enabled_extension_count: u32,
        pp_enabled_extension_names: *const *const c_char,
    }
    type VkCreateInstance =
        unsafe extern "C" fn(*const VkInstanceCreateInfo, *const c_void, *mut *mut c_void) -> i32;
    type VkDestroyInstance = unsafe extern "C" fn(*mut c_void, *const c_void);

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
    }

    let library = b"libvulkan.so.1\0";
    let create_name = b"vkCreateInstance\0";
    let destroy_name = b"vkDestroyInstance\0";
    // SAFETY: all pointers are valid NUL-terminated strings or outputs of the
    // loader API, and the Vk* structs match the Vulkan C ABI.
    unsafe {
        let loader = dlopen(library.as_ptr().cast(), RTLD_NOW | RTLD_LOCAL);
        if loader.is_null() {
            return Err("libvulkan.so.1 is not available; install a Vulkan ICD (for example mesa, vulkan-intel, vulkan-radeon or nvidia-utils)".into());
        }
        let create_ptr = dlsym(loader, create_name.as_ptr().cast());
        if create_ptr.is_null() {
            dlclose(loader);
            return Err(
                "the Vulkan loader does not export vkCreateInstance; install a working Vulkan ICD"
                    .into(),
            );
        }
        let destroy_ptr = dlsym(loader, destroy_name.as_ptr().cast());
        let create: VkCreateInstance = std::mem::transmute(create_ptr);
        let app_name = CString::new("droidloom-gui").unwrap();
        let app = VkApplicationInfo {
            s_type: 0,
            p_next: null(),
            p_application_name: app_name.as_ptr(),
            application_version: 0,
            p_engine_name: null(),
            engine_version: 0,
            api_version: (1 << 22) | (0 << 12),
        };
        let info = VkInstanceCreateInfo {
            s_type: 1,
            p_next: null(),
            flags: 0,
            p_application_info: &app,
            enabled_layer_count: 0,
            pp_enabled_layer_names: null(),
            enabled_extension_count: 0,
            pp_enabled_extension_names: null(),
        };
        let mut instance: *mut c_void = null_mut();
        let result = create(&info, null(), &mut instance);
        let ok = result == 0 && !instance.is_null();
        if ok && !destroy_ptr.is_null() {
            let destroy: VkDestroyInstance = std::mem::transmute(destroy_ptr);
            destroy(instance, null());
        }
        dlclose(loader);
        if ok {
            Ok(())
        } else {
            Err(format!(
                "no usable Vulkan ICD (vkCreateInstance returned {result}); Droidloom needs a working Vulkan driver and will not fall back to the broken OpenGL renderer. Install a Vulkan ICD (for example mesa, vulkan-intel, vulkan-radeon or nvidia-utils)"
            ))
        }
    }
}

fn main() {
    #[cfg(target_os = "linux")]
    if let Err(error) = require_vulkan() {
        eprintln!("droidloom-gui: {error}");
        std::process::exit(1);
    }
    application()
        .with_assets(denial_look_gpui::Assets)
        .run(|cx: &mut App| {
            denial_look_gpui::zoom_app(denial_look::Surface::Window);
            // Denial's Back gesture arrives as KEY_BACK, which GPUI names `back`.
            cx.bind_keys([
                KeyBinding::new("back", Back, None),
                KeyBinding::new("escape", Back, None),
            ]);
            let bounds = Bounds::centered(None, size(px(480.), px(820.)), cx);
            let open = cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_background: WindowBackgroundAppearance::Transparent,
                    titlebar: Some(TitlebarOptions {
                        title: Some("Droidloom".into()),
                        ..Default::default()
                    }),
                    app_id: Some(APP_ID.into()),
                    ..Default::default()
                },
                |window, cx| cx.new(|cx| Droidloom::new(window, cx)),
            );
            cx.spawn(async move |cx| {
                let Ok(window) = open.await else {
                    return;
                };
                let _ = window.update(cx, |view, window, cx| {
                    window.focus(&view.focus_handle(cx), cx);
                });
            })
            .detach();
            cx.on_window_closed(|cx, _| cx.quit()).detach();
            cx.activate(true);
        });
}
