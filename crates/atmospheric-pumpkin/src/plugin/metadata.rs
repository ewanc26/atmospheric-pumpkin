//! What the plugin tells Pumpkin about itself: its name, the sandbox
//! permissions it requests and the permission nodes it registers.

use pumpkin_plugin_api::PluginMetadata;
use pumpkin_plugin_api::permissions;

/// The plugin name. Pumpkin requires every registered permission node to use
/// it as its namespace, and names the data folder after it.
pub const NAME: &str = "atmospheric";

/// `/atp` itself, its usage line and `/atp link`: every player.
pub const NODE_COMMAND: &str = "atmospheric:command.atp";
/// `/atp post`: posts as the worker's logged-in account, so operators only.
pub const NODE_POST: &str = "atmospheric:command.atp.post";
/// `/atp notifications`: reads the worker account's notifications.
pub const NODE_NOTIFICATIONS: &str = "atmospheric:command.atp.notifications";
/// Receives the tick-driven notification digest on the action bar.
pub const NODE_DIGEST: &str = "atmospheric:digest";

/// Sets or resets other players' display and profile names (`/atpcraft name`).
pub const NODE_NAME_ADMIN: &str = "atmospheric:name.admin";

/// Reads the labeler service's status (`/atpcraft labeler`).
pub const NODE_LABELER_ADMIN: &str = "atmospheric:labeler.admin";

/// The sandbox permissions requested from Pumpkin.
///
/// - `network.tcp.connect` enables `wasi:sockets` connections to the bridge.
/// - `network.loopback` makes Pumpkin reject every non-loopback connect, so
///   the plugin never receives the unrestricted `http.outbound` permission.
/// - `fs.read.data` and `fs.write.data` expose the plugin's private data folder
///   for `config.json`. Write is needed to create the default file.
pub fn requested_permissions() -> Vec<String> {
    [
        permissions::NETWORK_TCP_CONNECT,
        permissions::NETWORK_LOOPBACK,
        permissions::FS_READ_DATA,
        permissions::FS_WRITE_DATA,
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

pub fn metadata() -> PluginMetadata {
    PluginMetadata {
        name: NAME.into(),
        version: env!("CARGO_PKG_VERSION").into(),
        authors: vec!["Ewan Croft (ewanc26)".into()],
        description: "AT Protocol (Bluesky) bridge: forwards commands and hooks to a loopback atmospheric worker".into(),
        dependencies: Vec::new(),
        permissions: requested_permissions(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_only_loopback_socket_and_data() {
        assert_eq!(
            requested_permissions(),
            [
                "network.tcp.connect",
                "network.loopback",
                "fs.read.data",
                "fs.write.data"
            ]
        );
    }

    #[test]
    fn nodes_use_the_plugin_namespace() {
        for node in [
            NODE_COMMAND,
            NODE_POST,
            NODE_NOTIFICATIONS,
            NODE_DIGEST,
            NODE_NAME_ADMIN,
            NODE_LABELER_ADMIN,
        ] {
            assert!(node.starts_with("atmospheric:"), "{node}");
        }
    }
}
