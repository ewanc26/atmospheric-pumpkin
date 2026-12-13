//! `/atp` — a small command tree over the worker protocol.
//!
//! Handlers describe the requested work and return. The scheduler performs
//! the bridge request and sends the formatted answer back to the player who
//! asked, so no command handler ever waits on ATProto or Pocket HTTP.

use pumpkin_plugin_api::command::{
    Arg, ArgumentType, Command, CommandError, CommandNode, CommandSender, ConsumedArgs, StringType,
};
use pumpkin_plugin_api::commands::CommandHandler;
use pumpkin_plugin_api::permission::{
    Permission, PermissionChild, PermissionDefault, PermissionLevel,
};
use pumpkin_plugin_api::text::TextComponent;
use pumpkin_plugin_api::uuid;
use pumpkin_plugin_api::{Context, Server};

use super::metadata;
use super::runtime::{self, Work, tell};
use super::work::Request;

/// Which name an `/atpcraft name` command changes.
#[derive(Debug, Clone, Copy)]
enum NameField {
    Display,
    Profile,
    All,
}

impl NameField {
    fn wire(self) -> &'static str {
        match self {
            Self::Display => "display",
            Self::Profile => "profile",
            Self::All => "all",
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Action {
    Status,
    Login,
    Logout,
    Refresh,
    Profile,
    Post,
    Chat,
    Notifications,
    Link,
    SkinUpload,
    NameSet(NameField),
    NameReset(NameField),
    NameInfo,
    LabelerStatus,
    BlueskyStatus,
    ColibriStatus,
    ColibriStart,
    ColibriReconnect,
    ColibriStop,
}

struct Atp {
    action: Action,
}

impl Atp {
    fn new(action: Action) -> Self {
        Self { action }
    }
}

/// Register the permission nodes and the command tree.
pub async fn register(context: &Context) {
    for permission in [
        Permission {
            node: metadata::NODE_COMMAND.into(),
            description: "Use /atp and its public reads".into(),
            default: PermissionDefault::Allow,
            children: Vec::<PermissionChild>::new(),
        },
        Permission {
            node: metadata::NODE_POST.into(),
            description: "Write as the atmospheric worker account".into(),
            default: PermissionDefault::Op(PermissionLevel::Four),
            children: Vec::new(),
        },
        Permission {
            node: metadata::NODE_NOTIFICATIONS.into(),
            description: "Read the worker account's notifications".into(),
            default: PermissionDefault::Op(PermissionLevel::Four),
            children: Vec::new(),
        },
        Permission {
            node: metadata::NODE_DIGEST.into(),
            description: "Receive the notification digest".into(),
            default: PermissionDefault::Op(PermissionLevel::Four),
            children: Vec::new(),
        },
        Permission {
            node: metadata::NODE_NAME_ADMIN.into(),
            description: "Set or reset other players' names".into(),
            default: PermissionDefault::Op(PermissionLevel::Three),
            children: Vec::new(),
        },
        Permission {
            node: metadata::NODE_LABELER_ADMIN.into(),
            description: "Read the labeler service's status".into(),
            default: PermissionDefault::Op(PermissionLevel::Three),
            children: Vec::new(),
        },
    ] {
        let _ = context.register_permission(&permission);
    }

    let command = Command::new(
        &["atp".to_string(), "atmospheric".to_string()],
        "AT Protocol bridge (server-side)",
    )
    .then(CommandNode::literal("status").execute(Atp::new(Action::Status)))
    .then(CommandNode::literal("login").execute(Atp::new(Action::Login)))
    .then(CommandNode::literal("logout").execute(Atp::new(Action::Logout)))
    .then(CommandNode::literal("refresh").execute(Atp::new(Action::Refresh)))
    .then(
        CommandNode::literal("profile").then(
            CommandNode::argument("subject", &ArgumentType::String(StringType::Greedy))
                .execute(Atp::new(Action::Profile)),
        ),
    )
    .then(
        CommandNode::literal("post").then(
            CommandNode::argument("text", &ArgumentType::String(StringType::Greedy))
                .execute(Atp::new(Action::Post)),
        ),
    )
    .then(
        CommandNode::literal("chat").then(
            CommandNode::argument("text", &ArgumentType::String(StringType::Greedy))
                .execute(Atp::new(Action::Chat)),
        ),
    )
    .then(CommandNode::literal("notifications").execute(Atp::new(Action::Notifications)))
    .then(CommandNode::literal("link").execute(Atp::new(Action::Link)))
    .then(CommandNode::literal("skin").execute(Atp::new(Action::SkinUpload)))
    .then(
        CommandNode::literal("colibri")
            .then(CommandNode::literal("status").execute(Atp::new(Action::ColibriStatus)))
            .then(CommandNode::literal("start").execute(Atp::new(Action::ColibriStart)))
            .then(CommandNode::literal("reconnect").execute(Atp::new(Action::ColibriReconnect)))
            .then(CommandNode::literal("stop").execute(Atp::new(Action::ColibriStop))),
    );
    context
        .register_command(command, metadata::NODE_COMMAND.to_string())
        .await;

    // atpcraft's /bluesky and /b start the player's own Bluesky sign-in. The
    // identity service's browser link does that and keeps the session (M70).
    let bluesky = Command::new(
        &["bluesky".to_string(), "b".to_string()],
        "Sign in to Bluesky in the browser",
    )
    .then(CommandNode::literal("status").execute(Atp::new(Action::BlueskyStatus)))
    .execute(Atp::new(Action::Link));
    context
        .register_command(bluesky, metadata::NODE_COMMAND.to_string())
        .await;
    let skin = Command::new(
        &["skin".to_string(), "s".to_string()],
        "Upload your Minecraft skin from the browser",
    )
    .execute(Atp::new(Action::SkinUpload));
    context
        .register_command(skin, metadata::NODE_COMMAND.to_string())
        .await;
    let word = ArgumentType::String(StringType::SingleWord);
    let atpcraft =
        Command::new(
            &["atpcraft".to_string()],
            "Set or reset atpcraft-style player names",
        )
        .then(
            CommandNode::literal("labeler")
                .then(CommandNode::literal("status").execute(Atp::new(Action::LabelerStatus))),
        )
        .then(
            CommandNode::literal("name")
                .then(name_branch("display", NameField::Display, &word))
                .then(name_branch("profile", NameField::Profile, &word))
                .then(name_branch("all", NameField::All, &word))
                .then(CommandNode::literal("info").then(
                    CommandNode::argument("player", &word).execute(Atp::new(Action::NameInfo)),
                )),
        );
    context
        .register_command(atpcraft, metadata::NODE_COMMAND.to_string())
        .await;
}

/// One `set`/`reset` pair under `/atpcraft name <field>`.
fn name_branch(literal: &str, field: NameField, word: &ArgumentType) -> CommandNode {
    CommandNode::literal(literal)
        .then(CommandNode::literal("set").then(
            CommandNode::argument("player", word).then(
                CommandNode::argument("name", word).execute(Atp::new(Action::NameSet(field))),
            ),
        ))
        .then(CommandNode::literal("reset").then(
            CommandNode::argument("player", word).execute(Atp::new(Action::NameReset(field))),
        ))
}

impl CommandHandler for Atp {
    async fn handle(
        &self,
        sender: CommandSender,
        server: Server,
        args: ConsumedArgs,
    ) -> Result<i32, CommandError> {
        run(self.action, &sender, &server, &args)
            .await
            .map_err(|message| {
                CommandError::CommandFailed(TextComponent::text(message.as_str()))
            })?;
        Ok(0)
    }
}

async fn run(
    action: Action,
    sender: &CommandSender,
    server: &Server,
    args: &ConsumedArgs,
) -> Result<(), String> {
    let request = build_request(action, sender, server, args)?;
    let allowed = match request.permission() {
        Some(node) => sender.has_permission(node.to_string()).await,
        None => true,
    };
    if !allowed {
        return Err("That command is limited to server operators.".into());
    }
    if request.is_write()
        && !runtime::runtime()
            .may_write_as_operator(sender, server)
            .await
    {
        return Err(
            "Writes through the worker account require the configured operator UUID.".into(),
        );
    }
    let target = sender.as_player().map(|player| player.get_name());
    runtime::runtime().queue(Work { request, target });
    tell(sender, "Queued; the result will appear here shortly.");
    Ok(())
}

fn build_request(
    action: Action,
    sender: &CommandSender,
    server: &Server,
    args: &ConsumedArgs,
) -> Result<Request, String> {
    if let Some(request) = build_name_request(action, server, args)? {
        return Ok(request);
    }
    Ok(match action {
        Action::Status => Request::Status,
        Action::Login => Request::Login,
        Action::Logout => Request::Logout,
        Action::Refresh => Request::Refresh,
        Action::Profile => Request::Profile(arg_text(args, "subject")?),
        Action::Post => Request::Post(arg_text(args, "text")?),
        Action::Chat => Request::Chat(arg_text(args, "text")?),
        Action::Notifications => Request::Notifications,
        Action::Link => {
            let Some(player) = sender.as_player() else {
                return Err("Run this command in chat, not from the console.".into());
            };
            Request::Link {
                player_uuid: uuid::to_string(player.get_id()),
                player_name: player.get_name(),
            }
        }
        Action::SkinUpload => {
            let Some(player) = sender.as_player() else {
                return Err("Run /atp skin in chat, not from the console.".into());
            };
            Request::SkinUpload {
                player_uuid: uuid::to_string(player.get_id()),
                player_name: player.get_name(),
            }
        }
        Action::NameSet(_) | Action::NameReset(_) | Action::NameInfo => {
            return Err("name actions are built separately".into());
        }
        Action::BlueskyStatus => {
            let Some(player) = sender.as_player() else {
                return Err("Run this command in chat, not from the console.".into());
            };
            Request::BlueskyStatus {
                player_uuid: uuid::to_string(player.get_id()),
                player_name: player.get_name(),
            }
        }
        Action::LabelerStatus => {
            let Some(player) = sender.as_player() else {
                return Err("Run this command in chat, not from the console.".into());
            };
            Request::LabelerStatus {
                player_uuid: uuid::to_string(player.get_id()),
            }
        }
        Action::ColibriStatus => Request::ColibriStatus,
        Action::ColibriStart => Request::ColibriStart,
        Action::ColibriReconnect => Request::ColibriReconnect,
        Action::ColibriStop => Request::ColibriStop,
    })
}

/// Build a name request for `/atpcraft name`. The name is validated before the
/// player is looked up, as atpcraft does.
fn build_name_request(
    action: Action,
    server: &Server,
    args: &ConsumedArgs,
) -> Result<Option<Request>, String> {
    let (field, name) = match action {
        Action::NameSet(field) => (field, Some(arg_text(args, "name")?)),
        Action::NameReset(field) => (field, None),
        Action::NameInfo => (NameField::All, None),
        _ => return Ok(None),
    };
    if name
        .as_deref()
        .is_some_and(|value| !valid_player_name(value))
    {
        return Err(
            "§cInvalid name. Only A-Z, a-z, 0-9, and underscores are allowed, max 16 characters."
                .into(),
        );
    }
    let target = arg_text(args, "player")?;
    let Some(player) = server.get_player_by_name(&target) else {
        return Err("§cPlayer not found".into());
    };
    let player_uuid = uuid::to_string(player.get_id());
    let player_name = player.get_name();
    Ok(Some(match action {
        Action::NameInfo => Request::NameInfo {
            player_uuid,
            player_name,
        },
        _ => Request::NameOverride {
            player_uuid,
            player_name,
            field: field.wire().to_string(),
            name,
        },
    }))
}

/// atpcraft's name rule: 1 to 16 ASCII letters, digits or underscores.
fn valid_player_name(name: &str) -> bool {
    (1..=16).contains(&name.len()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn arg_text(args: &ConsumedArgs, key: &str) -> Result<String, String> {
    match args.get_value(key) {
        Arg::Msg(value) | Arg::Simple(value) => Ok(value.clone()),
        other => Err(format!("Missing or invalid argument {key}: {other:?}")),
    }
}
