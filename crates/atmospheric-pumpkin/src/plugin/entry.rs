//! The `Plugin` implementation Pumpkin instantiates.

use pumpkin_plugin_api::logging::{LogLevel, log};
use pumpkin_plugin_api::{Context, Plugin, PluginMetadata};

use super::{commands, events, metadata, runtime, state, tasks};

/// The plugin instance. All state lives in [`state`], so this is a unit.
pub struct Atmospheric;

impl Plugin for Atmospheric {
    fn new() -> Self {
        Self
    }

    fn metadata(&self) -> PluginMetadata {
        metadata::metadata()
    }

    async fn on_load(&self, context: Context) -> pumpkin_plugin_api::Result<()> {
        // Never return Err for a bad settings file: Pumpkin would disable the
        // plugin, which would silently open a gated server. A broken file is
        // kept as `Config::Broken` and refuses logins instead.
        let (config, note) = state::read(&context.get_data_folder());
        if let Some(note) = note {
            let level = if matches!(config, state::Config::Ready(_)) {
                LogLevel::Info
            } else {
                LogLevel::Error
            };
            log(level, &note);
        }
        state::install(config.clone());
        runtime::install(&config);
        commands::register(&context).await;
        events::register(&context);
        tasks::schedule();
        Ok(())
    }
}
