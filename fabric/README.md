# Atmospheric Horizon Companion (Fabric)

Client-side Fabric companion for the Atmospheric Horizon Pumpkin bridge. It sends JSON
commands to the server on `atmospheric:play`, handles server events, and keeps all
AtProto credentials on the server plugin.

## Install

- Minecraft `26.4`, Fabric Loader `>=0.20.1`, Java `>=25`, Fabric API `0.169.3+26.4`.
- The in-game skin preview is disabled on 26.4 (the skin publish is unaffected).
- Copy the built jar from `build/libs/` into `mods/`.
- Join a server running the matching Atmospheric Horizon Pumpkin plugin.

## Build

The global Gradle properties force Java 17, so override both `JAVA_HOME` and Gradle's
Java home with the local Java 27 install:

```sh
cd fabric
export JAVA_HOME="$(/usr/libexec/java_home -v 27)"
./gradlew build -Dorg.gradle.java.home="$JAVA_HOME"
```

The artifact is `fabric/build/libs/atmospheric-horizon-companion-0.1.0.jar`.
`./gradlew build` also runs the pure-Java `protocolTest` self-test.

## Keybinds

| Key | Action |
| --- | --- |
| `G` | Post current text/location as `post.text` |
| `V` | Capture/post the latest screenshot (`post.screenshot`, `automatic=false`) |
| `B` | Publish snapshot (`snapshot.post`) |
| `H` | Request session status (`session.status`) |
| `F9` | Toggle the companion screen |

The F9 screen has Login, Status, Logout, Fetch player data, and authorization link
buttons. Only a Bluesky handle is kept locally; no ATProto credentials, bridge URL or
bridge token are stored.

## Protocol

Channel id: `atmospheric:play` (clientbound and serverbound). Each custom payload
contains one binary envelope:

```
0..4   ASCII "ATMP"
4      version = 1
5      kind (0 = client JSON command, 1 = server JSON event)
6..10  little-endian u32 message id
10..12 little-endian u16 total chunks
12..14 little-endian u16 chunk index
14..16 little-endian u16 payload length
16..   UTF-8 JSON bytes
```

Limits: chunk payload `<= 28672` bytes, total chunks `<= 4096`, reassembled message
`<= 8 MiB`. Bad magic/version/kind/index/total/length, duplicate indices and oversized
messages reset reassembly. Incomplete assemblies expire after 60 seconds. The JSON id
is a u64; the envelope carries its low 32 bits.

Client commands (`v=1`): `session.start`, `session.status`, `session.logout`,
`post.text`, `post.screenshot`, `snapshot.post`, `playerdata.fetch`, `skin.apply`.
Server events (`v=1`): `status`, `session.authorize`, `session.ready`, `session.failed`,
`posted`, `playerdata.restore`, `skin.image`.

Security: authorization URLs are never logged, broadcast, displayed in chat or on the
HUD. They are held in memory only and used solely to open the system browser or copy
the URL to the requesting player's clipboard when the matching button is pressed.

## Limitations

- No mixins are shipped. Screenshots use vanilla `Screenshot.grab` on the main render
  target and read the resulting PNG locally; filesystem paths are never sent.
- `skin.image` PNG bytes are validated as a 64x64 PNG and applied to the local player's
  current downloaded body texture through public rendering APIs. The skin profile
  (model/cape/elytra) and remote players' views are unchanged; default or shared texture
  paths are refused. The F9 screen and HUD report the applied/failed result.
- `playerdata.restore` only reports version/aspect count locally. Inventory and other
  authoritative state remain server-side.
- Only public Fabric API hooks and Minecraft/Gson classes are used; no HTTP client or
  ATProto library is bundled.
