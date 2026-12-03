//! Android biometric unlock: a thin Tauri plugin bridge to the Keystore-backed
//! Kotlin implementation. The vault key is unwrapped on the native side and
//! never crosses into the WebView.

use serde::{Deserialize, Serialize};
#[cfg(target_os = "android")]
use tauri::plugin::PluginHandle;
use tauri::plugin::{Builder, TauriPlugin};
#[cfg(target_os = "android")]
use tauri::Manager;
use tauri::Runtime;

/// Availability/enabled state reported to the frontend (no secrets).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BiometricStatus {
    pub available: bool,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Managed handle to the Kotlin `BiometricPlugin` (Android only).
#[cfg(target_os = "android")]
pub struct Biometric<R: Runtime>(pub PluginHandle<R>);

/// Registers the Android `BiometricPlugin`; a no-op on desktop.
pub fn init<R: Runtime>() -> TauriPlugin<R> {
    let builder = Builder::new("biometric");
    #[cfg(target_os = "android")]
    let builder = builder.setup(|app, api| {
        let handle = api.register_android_plugin("com.passm.app", "BiometricPlugin")?;
        app.manage(Biometric(handle));
        Ok(())
    });
    builder.build()
}

/// Clones the managed plugin handle for a Rust-initiated command.
#[cfg(target_os = "android")]
pub fn handle(app: &tauri::AppHandle<tauri::Wry>) -> Result<PluginHandle<tauri::Wry>, String> {
    app.try_state::<Biometric<tauri::Wry>>()
        .map(|state| state.0.clone())
        .ok_or_else(|| "biometric plugin not initialized".to_string())
}
