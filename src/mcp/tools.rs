//! The MCP tools. Each reads its arguments from a JSON object and answers with JSON.

use tokio::time::Instant;

use serde_json::{Map, Value, json};

use crate::player::Status;
use crate::stats::Period;

use super::Ctx;
use super::songs::compact;

/// Why a tool failed, as a sentence for the assistant.
#[derive(Debug)]
pub struct ToolError(pub String);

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
    json!({
        "status": status,
        "current": view.current.as_ref().map(|e| compact(&e.song)),
        "positionSecs": view.position_ms / 1000,
        "upNext": view.upcoming.iter().map(|e| compact(&e.song)).collect::<Vec<_>>(),
    })
}
