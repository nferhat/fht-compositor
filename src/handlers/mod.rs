pub mod background_effect;
mod buffer;
mod compositor;
mod data_control;
mod data_device;
mod dmabuf;
#[cfg(feature = "udev-backend")]
mod drm_lease;
#[cfg(feature = "udev-backend")]
mod drm_syncobj;
mod ext_workspace;
mod foreign_toplevel_list;
mod fractional_scale;
#[cfg(feature = "udev-backend")]
pub mod gamma_control;
mod hyprland_global_shortcuts;
mod idle_inhibit;
pub mod image_copy_capture;
mod input_method;
mod keyboard_shortcuts_inhibit;
mod layer_shell;
mod output;
mod output_management;
mod pointer_constraints;
mod primary_selection;
mod screencopy;
mod seat;
mod security_context;
mod selection;
pub mod session_lock;
mod shm;
mod virtual_keyboard;
mod xdg_activation;
mod xdg_decoration;
mod xdg_dialog;
mod xdg_foreign;
mod xdg_shell;

smithay::delegate_dispatch2!(crate::state::State);
