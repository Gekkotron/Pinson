//! The MCP tools. Each reads its arguments from a JSON object and answers with JSON.

use tokio::time::Instant;

use serde_json::{Map, Value, json};

use rand::seq::SliceRandom;

use crate::player::Status;
use crate::playlists::PlaylistError;
use crate::queue::AddAt;
use crate::song::{Song, valid_video_id};
use crate::stats::Period;

use super::Ctx;
use super::songs::{MAX_SONG_IDS, UnknownSongs, compact, resolve};

/// Why a tool failed, as a sentence for the assistant.
#[derive(Debug)]
pub struct ToolError(pub String);

impl From<PlaylistError> for ToolError {
    fn from(e: PlaylistError) -> Self {
        ToolError(e.to_string())
    }
}

impl From<anyhow::Error> for ToolError {
    fn from(e: anyhow::Error) -> Self {
        ToolError(format!("{e:#}"))
    }
}

type ToolResult = Result<Value, ToolError>;

fn err(msg: impl Into<String>) -> ToolError {
    ToolError(msg.into())
}

/// The arguments as an object; `null` or missing counts as `{}`.
fn object(args: &Value) -> Result<Map<String, Value>, ToolError> {
    match args {
        Value::Null => Ok(Map::new()),
        Value::Object(m) => Ok(m.clone()),
        _ => Err(err("arguments must be an object")),
    }
}

fn opt_str<'a>(args: &'a Map<String, Value>, name: &str) -> Result<Option<&'a str>, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(err(format!("{name} must be a string"))),
    }
}

fn req_str<'a>(args: &'a Map<String, Value>, name: &str) -> Result<&'a str, ToolError> {
    opt_str(args, name)?.ok_or_else(|| err(format!("{name} is required")))
}

/// An integer argument within `min..=max`, `default` when absent.
fn int_in(
    args: &Map<String, Value>,
    name: &str,
    min: i64,
    max: i64,
    default: i64,
) -> Result<i64, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_i64()
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| err(format!("{name} must be an integer from {min} to {max}"))),
    }
}

/// Runs one tool. An unknown name is a `ToolError`.
pub async fn call(ctx: &Ctx, name: &str, args: &Value) -> ToolResult {
    let args = object(args)?;
    match name {
        "recent_plays" => recent_plays(ctx, &args).await,
        "listening_stats" => listening_stats(ctx, &args).await,
        "search_songs" => search_songs(ctx, &args).await,
        "list_playlists" => Ok(list_playlists(ctx)),
        "get_playlist" => get_playlist(ctx, &args),
        "now_playing" => Ok(now_playing(ctx)),
        "create_playlist" => create_playlist(ctx, &args).await,
        "add_to_playlist" => add_to_playlist(ctx, &args).await,
        "rename_playlist" => rename_playlist(ctx, &args),
        "play" => play(ctx, &args).await,
        "add_to_queue" => add_to_queue(ctx, &args).await,
        "pause" => {
            ctx.services.player.pause().await?;
            Ok(now_playing(ctx))
        }
        "resume" => {
            ctx.services.player.resume().await?;
            Ok(now_playing(ctx))
        }
        "skip" => {
            let moved = ctx.services.player.skip(None).await?;
            moved_state(ctx, moved)
        }
        "previous" => {
            let moved = ctx.services.player.previous(None).await?;
            moved_state(ctx, moved)
        }
        _ => Err(err(format!("unknown tool {name}"))),
    }
}

async fn recent_plays(ctx: &Ctx, args: &Map<String, Value>) -> ToolResult {
    let limit = int_in(args, "limit", 1, 200, 50)? as usize;
    let before = match args.get("before") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_i64().ok_or_else(|| err("before must be an integer"))?),
    };
    let query = opt_str(args, "query")?.map(str::to_owned);
    let history = ctx.services.history.clone();
    let plays = tokio::task::spawn_blocking(move || history.page(query.as_deref(), before, limit))
        .await
        .map_err(anyhow::Error::from)??;
    // The cursor is the last play fetched, so a page of only hidden plays still moves on.
    let next_before = (plays.len() == limit)
        .then(|| plays.last().map(|p| p.id))
        .flatten();
    let hidden = ctx.services.hidden.snapshot();
    let plays: Vec<Value> = plays
        .iter()
        .filter(|p| !hidden.hides(&p.song))
        .map(|p| {
            let mut v = compact(&p.song);
            v["playId"] = json!(p.id);
            v["playedAt"] = json!(p.played_at);
            v
        })
        .collect();
    let mut out = json!({ "plays": plays });
    if let Some(id) = next_before {
        out["nextBefore"] = json!(id);
    }
    Ok(out)
}

async fn listening_stats(ctx: &Ctx, args: &Map<String, Value>) -> ToolResult {
    let period = match opt_str(args, "period")? {
        None => Period::Month,
        Some(p) => {
            Period::parse(p).ok_or_else(|| err("period must be week, month, year or all"))?
        }
    };
    let tz = opt_str(args, "tz")?
        .and_then(|t| t.parse::<chrono_tz::Tz>().ok())
        .unwrap_or(chrono_tz::Tz::UTC);
    let cutoff = period.cutoff(chrono::Utc::now());
    let history = ctx.services.history.clone();
    let mut plays = tokio::task::spawn_blocking(move || history.since(cutoff))
        .await
        .map_err(anyhow::Error::from)??;
    let hidden = ctx.services.hidden.snapshot();
    plays.retain(|(_, song)| !hidden.hides(song));
    let stats = crate::stats::compute(&plays, tz, period);
    let top_songs: Vec<Value> = stats
        .top_songs
        .iter()
        .map(|t| {
            let mut v = compact(&t.song);
            v["plays"] = json!(t.plays);
            v
        })
        .collect();
    let top_artists: Vec<Value> = stats
        .top_artists
        .iter()
        .map(|a| json!({"name": a.name, "plays": a.plays}))
        .collect();
    Ok(json!({
        "period": stats.period,
        "plays": stats.plays,
        "listenedSecs": stats.listened_secs,
        "songs": stats.songs,
        "artists": stats.artists,
        "topSongs": top_songs,
        "topArtists": top_artists,
        "byHour": stats.by_hour,
    }))
}

async fn search_songs(ctx: &Ctx, args: &Map<String, Value>) -> ToolResult {
    let query = req_str(args, "query")?.trim();
    if query.is_empty() {
        return Err(err("query must not be blank"));
    }
    let limit = int_in(args, "limit", 1, 20, 10)? as usize;
    let mut songs = ctx
        .services
        .searcher
        .search(query)
        .await
        .map_err(|e| err(format!("search failed: {e:#}")))?;
    songs.truncate(limit);
    ctx.seen.remember(&songs);
    Ok(json!({ "songs": songs.iter().map(compact).collect::<Vec<_>>() }))
}

fn list_playlists(ctx: &Ctx) -> Value {
    let playlists: Vec<Value> = ctx
        .services
        .playlists
        .list()
        .iter()
        .map(|p| json!({"id": p.id, "name": p.name, "songCount": p.song_count}))
        .collect();
    json!({ "playlists": playlists })
}

fn get_playlist(ctx: &Ctx, args: &Map<String, Value>) -> ToolResult {
    let id = req_str(args, "id")?;
    let playlist = ctx
        .services
        .playlists
        .get(id)
        .ok_or_else(|| err(format!("no playlist {id}")))?;
    Ok(json!({
        "id": playlist.id,
        "name": playlist.name,
        "songs": playlist.songs.iter().map(compact).collect::<Vec<_>>(),
    }))
}

fn now_playing(ctx: &Ctx) -> Value {
    let view = ctx.services.player.state().view(Instant::now());
    let status = match view.status {
        Status::Playing => "playing",
        Status::Paused => "paused",
        Status::Stopped => "stopped",
    };
    // Queued songs may be in no source yet; remember them so their IDs can be saved.
    let known: Vec<Song> = view
        .current
        .iter()
        .chain(view.upcoming.iter())
        .map(|e| e.song.clone())
        .collect();
    ctx.seen.remember(&known);
    json!({
        "status": status,
        "current": view.current.as_ref().map(|e| compact(&e.song)),
        "positionSecs": view.position_ms / 1000,
        "upNext": view.upcoming.iter().map(|e| compact(&e.song)).collect::<Vec<_>>(),
    })
}

/// `now_playing` after a skip or previous; `moved` false means nothing was playing.
fn moved_state(ctx: &Ctx, moved: bool) -> ToolResult {
    if moved {
        Ok(now_playing(ctx))
    } else {
        Err(err("nothing is playing"))
    }
}

/// Reads `songIds` (1..=MAX_SONG_IDS strings) and resolves them. Any id that is not a
/// YouTube video id, or is unknown, fails the whole call, so nothing is changed by a
/// half-known list.
async fn songs_arg(ctx: &Ctx, args: &Map<String, Value>) -> Result<Vec<Song>, ToolError> {
    let bad = || {
        err(format!(
            "songIds must be a list of 1 to {MAX_SONG_IDS} song IDs"
        ))
    };
    let ids = args
        .get("songIds")
        .and_then(Value::as_array)
        .filter(|a| (1..=MAX_SONG_IDS).contains(&a.len()))
        .ok_or_else(bad)?
        .iter()
        .map(|v| v.as_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>()
        .ok_or_else(bad)?;
    if let Some(odd) = ids.iter().find(|id| !valid_video_id(id)) {
        let shown: String = odd.chars().take(20).collect();
        return Err(err(format!(
            "{shown:?} is not a song ID (11 letters, digits, - or _). Take IDs from search_songs or recent_plays; nothing was changed."
        )));
    }
    match resolve(ctx, &ids).await? {
        Ok(songs) => Ok(songs),
        Err(UnknownSongs(unknown)) => Err(err(format!(
            "unknown song IDs: {}. Find them with search_songs first; nothing was changed.",
            unknown.join(", ")
        ))),
    }
}

async fn create_playlist(ctx: &Ctx, args: &Map<String, Value>) -> ToolResult {
    let name = req_str(args, "name")?;
    let songs = songs_arg(ctx, args).await?;
    let playlist = ctx.services.playlists.create(name, songs)?;
    Ok(json!({
        "id": playlist.id,
        "name": playlist.name,
        "songCount": playlist.songs.len(),
    }))
}

async fn add_to_playlist(ctx: &Ctx, args: &Map<String, Value>) -> ToolResult {
    let id = req_str(args, "id")?;
    let songs = songs_arg(ctx, args).await?;
    let outcome = ctx.services.playlists.add_songs(id, songs)?;
    Ok(json!({ "added": outcome.added, "skipped": outcome.skipped }))
}

fn rename_playlist(ctx: &Ctx, args: &Map<String, Value>) -> ToolResult {
    let id = req_str(args, "id")?;
    let name = req_str(args, "name")?;
    let playlist = ctx.services.playlists.rename(id, name)?;
    Ok(json!({ "id": playlist.id, "name": playlist.name }))
}

async fn play(ctx: &Ctx, args: &Map<String, Value>) -> ToolResult {
    let playlist_id = opt_str(args, "playlistId")?;
    let has_ids = args.get("songIds").is_some_and(|v| !v.is_null());
    let mut songs = match (playlist_id, has_ids) {
        (Some(id), false) => {
            let playlist = ctx
                .services
                .playlists
                .get(id)
                .ok_or_else(|| err(format!("no playlist {id}")))?;
            if playlist.songs.is_empty() {
                return Err(err(format!("playlist {id} has no songs")));
            }
            playlist.songs
        }
        (None, true) => songs_arg(ctx, args).await?,
        _ => return Err(err("give either playlistId or songIds")),
    };
    match args.get("shuffle") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => songs.shuffle(&mut rand::rng()),
        Some(_) => return Err(err("shuffle must be true or false")),
    }
    let first = compact(&songs[0]);
    let count = ctx.services.player.play_all(songs).await?;
    Ok(json!({ "count": count, "first": first }))
}

async fn add_to_queue(ctx: &Ctx, args: &Map<String, Value>) -> ToolResult {
    let at = match opt_str(args, "at")? {
        None | Some("end") => AddAt::End,
        Some("next") => AddAt::Next,
        Some(_) => return Err(err("at must be \"next\" or \"end\"")),
    };
    let songs = songs_arg(ctx, args).await?;
    let outcome = ctx.services.player.add(songs, at).await?;
    Ok(json!({ "added": outcome.count }))
}

/// One tool of a tools/list reply.
fn tool(
    name: &str,
    description: &str,
    properties: Value,
    required: &[&str],
    read_only: bool,
    destructive: bool,
) -> Value {
    let annotations = if read_only {
        json!({ "readOnlyHint": true })
    } else {
        json!({ "readOnlyHint": false, "destructiveHint": destructive })
    };
    json!({
        "name": name,
        "description": description,
        "inputSchema": { "type": "object", "properties": properties, "required": required },
        "annotations": annotations,
    })
}

/// The `tools` array of a tools/list reply.
pub fn definitions() -> Value {
    let song_ids = |what: &str| {
        json!({
            "type": "array",
            "items": { "type": "string" },
            "minItems": 1,
            "maxItems": MAX_SONG_IDS,
            "description": what,
        })
    };
    json!([
        tool(
            "recent_plays",
            "Lists what the listener played, newest first. Use it to learn their taste; pass nextBefore back as before to read older plays.",
            json!({
                "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 50, "description": "How many plays to return." },
                "before": { "type": "integer", "description": "Cursor: only plays older than this playId (use nextBefore from the previous page)." },
                "query": { "type": "string", "description": "Only plays whose title or artist matches this text." }
            }),
            &[],
            true,
            false
        ),
        tool(
            "listening_stats",
            "Summarises listening over a period: play counts, listening time, top songs, top artists and plays by hour of day.",
            json!({
                "period": { "type": "string", "enum": ["week", "month", "year", "all"], "default": "month", "description": "How far back to look." },
                "tz": { "type": "string", "description": "IANA time zone for byHour, such as Europe/Paris. Defaults to UTC." }
            }),
            &[],
            true,
            false
        ),
        tool(
            "search_songs",
            "Finds songs by title and artist. Use it to get song IDs for create_playlist, add_to_playlist, play or add_to_queue.",
            json!({
                "query": { "type": "string", "description": "Title and artist, such as \"Daft Punk Around the World\"." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 20, "default": 10, "description": "How many songs to return." }
            }),
            &["query"],
            true,
            false
        ),
        tool(
            "list_playlists",
            "Lists the playlists with their IDs, names and song counts.",
            json!({}),
            &[],
            true,
            false
        ),
        tool(
            "get_playlist",
            "Returns one playlist with its songs, in order. Get the id from list_playlists.",
            json!({ "id": { "type": "string", "description": "Playlist ID from list_playlists." } }),
            &["id"],
            true,
            false
        ),
        tool(
            "now_playing",
            "Shows what is playing now: status, current song, position in seconds and the songs up next.",
            json!({}),
            &[],
            true,
            false
        ),
        tool(
            "create_playlist",
            "Creates a playlist from songs, in the order given. IDs must come from recent_plays, listening_stats, search_songs, now_playing or get_playlist.",
            json!({
                "name": { "type": "string", "description": "Playlist name." },
                "songIds": song_ids("Song IDs, in playlist order.")
            }),
            &["name", "songIds"],
            false,
            false
        ),
        tool(
            "add_to_playlist",
            "Appends songs to an existing playlist; songs already in it are skipped. IDs must come from recent_plays, listening_stats, search_songs, now_playing or get_playlist.",
            json!({
                "id": { "type": "string", "description": "Playlist ID from list_playlists." },
                "songIds": song_ids("Song IDs to append.")
            }),
            &["id", "songIds"],
            false,
            false
        ),
        tool(
            "rename_playlist",
            "Renames a playlist.",
            json!({
                "id": { "type": "string", "description": "Playlist ID from list_playlists." },
                "name": { "type": "string", "description": "The new name." }
            }),
            &["id", "name"],
            false,
            false
        ),
        tool(
            "play",
            "Replaces the queue and starts playing now. Give either playlistId or songIds, not both. Use add_to_queue to keep what is playing.",
            json!({
                "playlistId": { "type": "string", "description": "Play this playlist (from list_playlists)." },
                "songIds": song_ids("Play these songs instead of a playlist."),
                "shuffle": { "type": "boolean", "default": false, "description": "Play in random order." }
            }),
            &[],
            false,
            true
        ),
        tool(
            "add_to_queue",
            "Adds songs to the queue without interrupting the current song.",
            json!({
                "songIds": song_ids("Song IDs to queue."),
                "at": { "type": "string", "enum": ["next", "end"], "default": "end", "description": "Play them right after the current song, or at the end of the queue." }
            }),
            &["songIds"],
            false,
            false
        ),
        tool(
            "pause",
            "Pauses playback and returns the new state.",
            json!({}),
            &[],
            false,
            false
        ),
        tool(
            "resume",
            "Resumes paused playback and returns the new state.",
            json!({}),
            &[],
            false,
            false
        ),
        tool(
            "skip",
            "Skips to the next song and returns the new state.",
            json!({}),
            &[],
            false,
            false
        ),
        tool(
            "previous",
            "Goes back to the previous song and returns the new state.",
            json!({}),
            &[],
            false,
            false
        ),
    ])
}
