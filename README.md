# Pinson

<img src="web/img/pinson.svg" width="96" alt="Pinson logo: a chaffinch singing inside a glowing ring that ends in a music note">

*Gekkotron*

Pinson (French for chaffinch, as in *gai comme un pinson*) is a small house music server and music app. It does the following:

- Searches YouTube Music for songs, albums and playlists (suggests searches as you type, and lists your recent searches on every device), and opens an album or playlist to play it, shuffle it or add it to the queue.
- Finds a song from a line of its lyrics you remember: type the line on Search and the top songs show the line they matched.
- Keeps a "play next" queue.
- Sleep timer: 15 to 90 minutes (the last 30 s fade out) or end of the song, then Pinson pauses. Set with `PUT /api/sleep`.
- Autoplay: when the queue ends, keeps playing songs like the last queued one (from the YouTube Music radio), and lists them under Up next.
- Mixes for you on Home: the YouTube Music radio of songs you played recently or favorited.
- Follows artists: new albums and singles show on Home ("New releases"), checked every 12 hours.
- Don't play this again: hide a song or an artist from autoplay and the Home mixes (songs you pick yourself still play). See `/api/hidden`.
- Remembers favorite songs (one tap shuffles and plays them all).
- Can keep your favorites' audio on the server (a switch on the Favorites page), so they play instantly and keep playing when YouTube or `yt-dlp` breaks. MP3s with ID3 tags, cover art and available lyrics are saved in `offline/Artist - Title.mp3` next to the database. `MUSIC_OFFLINE_MAX_GB` controls the storage limit.
- Keeps every song you play; find one again in Recently played (search it, grouped by day).
- Health page: shows whether YouTube playback works (a one-tap check), the Pinson version and the git commit it was built from, the yt-dlp, ffmpeg and deno versions, and the recent warnings and errors, and updates yt-dlp from the phone. When 3 songs in a row fail to open, Pinson runs the check itself. If YouTube playback is broken, the app shows a banner that leads to the update, MQTT tells the home hub, and autoplay plays favorites saved on the server until a check passes again.
- Stores your own playlists (create, rename, reorder, save an album as a playlist).
- Shows synced lyrics from LRCLIB, with plain lyrics from LRCLIB or YouTube Music as a fallback. The **Sources** button above the lyrics sets which sources are asked and in what order, and can prefer word-by-word timing. The full-screen button on the lyrics hides the cover (laptop) or the song controls (phone), so the lyrics take the whole width.
- Lets an AI assistant (Claude Code, Codex) read your listening history, build playlists and control playback; see [AI assistant (MCP)](#ai-assistant-mcp).
- Plays the queue on the output you choose: this browser tab ("This device"), the home speakers through `nidoo-sound`, Snapcast clients, Chromecast devices, UPnP/DLNA renderers and Sonos speakers, AirPlay speakers, a `/stream.mp3` link for VLC or a browser, this computer's sound card, or a log-only output for trying it out.

## Screenshots

<img src="docs/screenshots/laptop-home.webp" alt="Pinson on a laptop: Home with mixes made from recent plays, your playlists, and the player bar">

<p>
  <img src="docs/screenshots/phone-home.webp" width="24%" alt="Phone: Home with mixes and playlists">
  <img src="docs/screenshots/phone-now.webp" width="24%" alt="Phone: Now playing, tinted with the cover colour">
  <img src="docs/screenshots/phone-lyrics.webp" width="24%" alt="Phone: synced lyrics">
  <img src="docs/screenshots/phone-history.webp" width="24%" alt="Phone: Recently played, grouped by day">
</p>

<p>
  <img src="docs/screenshots/laptop-now.webp" width="49%" alt="Laptop: Now playing with synced lyrics">
  <img src="docs/screenshots/laptop-playlist.webp" width="49%" alt="Laptop: a playlist in the Matin theme">
</p>

<img src="docs/screenshots/tv-lyrics.webp" alt="TV: the /lyrics big-screen view, with the text size pill">

From the top: Home on a laptop; Home, Now playing, lyrics and Recently played on a phone; Now playing and a playlist (Matin theme) on a laptop; the `/lyrics` view on a TV. The library is a demo one, played with `--engine log`.

## How it works

Audio comes from `yt-dlp` piped into `ffmpeg`, then streams as paced PCM over TCP to [`nidoo-sound`](https://github.com/Gekkotron/Nidoo/tree/main/crates/nidoo-sound), the home multi-room audio server that drives the speakers. It runs on its own; the Nidoo hub is not needed. Pinson keeps each song's resolved YouTube info for 5 h in the system temp folder, so a seek, Previous or the queued next song start in under a second. The server also serves a web app (a phone layout and a laptop layout) and an HTTP/WebSocket API on port 8082.

**Choosing where music plays.** On first run the web app asks "Where should the music play?". The picker offers **This device** first, then Nidoo (with the address of `nidoo-sound`), Snapcast, Stream URL, This computer, and one row per Chromecast, per UPnP/DLNA renderer and per AirPlay speaker found on the network. This computer appears only when the server has a usable sound card. The choice is saved for the next start. The Output button (sidebar, and Home on a phone) reopens the picker. `--engine` / `MUSIC_ENGINE` fixes the output at startup instead (`nidoo`, `snapcast`, `chromecast`, `upnp`, `airplay`, `stream`, `local` or `log`); a choice made in the app is remembered only when `MUSIC_ENGINE` is not set. `--engine log` gives a silent, log-only output for trying Pinson out. The Speakers button shows only when the current output supports it.

**This device.** Open the web app on a phone or laptop and tap **This device** in the output picker: that tab plays the music, with lock-screen controls. Pinson streams it as MP3 (192 kbit/s, encoded with `ffmpeg`). The page must stay open, but it can be in the background or the screen can lock. The phone keeps playing with the screen locked (tested on Android with Chrome; iPhone is untested). If the tab closes or its connection drops cleanly, Pinson pauses after about 10 s (a silent network loss is not detected) and the output stays "This device". Reopen the page and it is the player again, paused. Another browser takes over with **Play here** on Now playing.

**Loudness.** Pinson measures every song as it loads and plays it at about the same loudness on every output, so a quiet old song and a loud modern one sound alike. It picks one gain per song, so a quiet intro stays quiet and a fade-out still fades. `--loudness off` plays songs as they are.

**Sendspin speakers.** [`nidoo-sound`](https://github.com/Gekkotron/Nidoo/tree/main/crates/nidoo-sound) is a Sendspin-compatible server, so Pinson plays on any [Sendspin](https://www.sendspin-audio.com/) player it finds: Nidoo satellites, other Sendspin speakers, or a browser player. Every allowed player plays the same music in sync. New players wait for you to press **Allow** in the Speakers sheet. With the Nidoo output, the sheet also has an "Also play on this device" switch that makes this browser one of them. Pinson itself does not speak Sendspin; it only feeds `nidoo-sound`.

**Snapcast.** Pinson can feed a [Snapcast](https://github.com/badaix/snapcast) server, which plays the same music in sync on every Snapcast client. Add this line to `snapserver.conf`, under `[stream]`:

```ini
source = tcp://0.0.0.0:4953?name=Pinson&mode=server&sampleformat=48000:16:2
```

In `mode=server`, snapserver listens and Pinson connects to it. In the picker, type the snapserver address (`host:4953`). A snapserver found on the network by mDNS fills in its address for you. The Speakers button lists every Snapcast client, with its volume and mute. Pausing stops the stream; snapserver plays what it already buffered (about 1 s).

**Chromecast.** Pinson can play on a Chromecast, a Google Nest speaker or any other Cast device. Devices on the same network show up in the picker by themselves (mDNS), one row each. Pick one and tap Use. Inside Docker, discovery needs `network_mode: host`, which `compose.yml` already uses.

The device fetches the music from Pinson over HTTP, so Pinson's port (`--port`, 8082 by default) must accept inbound TCP from the device. Pinson tells the device its own address on the network facing it. If the device must use another address, for example behind a proxy, set `MUSIC_PUBLIC_URL` (`http://` or `https://`). If the device can't fetch the stream, Pinson pauses and logs `the Cast device couldn't play <url>: check MUSIC_PUBLIC_URL and the firewall`.

To start on a Chromecast, set `MUSIC_ENGINE=chromecast` and `MUSIC_CHROMECAST` to its name, its Cast id (with or without dashes) or `host:port`. A bare host gets port 8009. Pinson also keeps a device it was using when it goes offline: the row stays as the current output.

The Speakers button gives the device one speaker, `cast`, with volume and mute. The song title, artist and artwork show on the device. Pausing or resuming on the device, or from the Google Home app, pauses or resumes Pinson. When another app takes the device, Pinson pauses. There is a gap of 1 to 3 s between songs while the device loads the next one, and the same gap after a seek. The device keeps Pinson's receiver app across songs and seeks; when the queue ends, Pinson stops the app after 20 s, so the device goes back to idle.

**UPnP / DLNA and Sonos.** Pinson can play on a UPnP/DLNA media renderer: many smart TVs, network receivers and speakers, and Sonos. Renderers on the same network show up in the picker by themselves (SSDP), one row each. Inside Docker, discovery needs `network_mode: host`, which `compose.yml` already uses.

Like a Cast device, the renderer fetches the music from Pinson over HTTP, so Pinson's port (`--port`) must accept inbound TCP from it, and `MUSIC_PUBLIC_URL` applies the same way. If the renderer can't fetch the stream, Pinson pauses and logs `the renderer couldn't play <url>: check MUSIC_PUBLIC_URL and the firewall`.

To start on one, set `MUSIC_ENGINE=upnp` and `MUSIC_UPNP` to its friendly name, its UDN (with or without `uuid:`) or its description URL. The Speakers button gives the renderer one speaker, `upnp`, with volume and mute. Pausing or resuming on the device (its remote or app) pauses or resumes Pinson, and when another source takes the renderer, Pinson pauses. There is a gap of 1 to 3 s between songs while the renderer loads the next one, and the same gap after a seek. The position is polled from the renderer, so it is accurate to about 1 s. Sonos plays Pinson's music as a radio stream, so the song title may not show on its app.

**AirPlay.** Pinson can play on AirPlay 2 speakers that pair without a code, such as a HomePod, and on AirPlay 1 (RAOP) speakers, such as an AirPort Express or a receiver app on a computer. Speakers on the same network show up in the picker by themselves (mDNS, `_airplay._tcp` and `_raop._tcp`), one row each, even when a speaker answers on both. Inside Docker, discovery needs `network_mode: host`, which `compose.yml` already uses. Speakers protected by a password are not listed. Devices that ask for a code, such as an Apple TV, are not listed yet.

AirPlay buffers about 2 s of audio in the speaker, so pause, skip and seek take about 2 s to be heard. `MUSIC_AIRPLAY_LATENCY_MS` sets that buffer (500 to 5000). The speaker sends timing requests to Pinson over UDP on random ports, so a host firewall must let them through. AirPlay speakers don't report their volume: Pinson sets it when it connects, starting at 50 %. When another device takes the speaker, Pinson pauses and doesn't take it back.

To start on one, set `MUSIC_ENGINE=airplay` and `MUSIC_AIRPLAY` to its name, its id or `host[:port]`. A bare host is tried on port 7000 (AirPlay 2), then 5000 (AirPlay 1). The Speakers button gives the speaker one entry, `airplay`, with volume and mute.

**Stream URL.** While Stream URL is the current output, Pinson serves one endless MP3 (192 kbit/s, 48 kHz stereo) at `http://<pinson host>:8082/stream.mp3`. Open it in VLC or a browser; several listeners at once are fine. It plays silence while paused. The progress bar is approximate, because the player's buffer is unknown; tune `MUSIC_STREAM_LATENCY_MS` to match it. The picker shows the link with a Copy button. Choosing another output ends the stream.

**This computer.** Plays on the server's own default sound card, through `cpal`. The device must do 48 kHz. The Speakers button gives it a software volume, which is not saved across restarts. This is the cargo feature `local-audio`, on by default. On Linux, building it needs `libasound2-dev` and `pkg-config`. `cargo build --no-default-features` leaves it out. The Docker image is built without it, because a container usually can't reach the host's sound card.

## Prerequisites (macOS)

- Install the tools:

  ```sh
  brew install ffmpeg yt-dlp
  ```

- Rust, stable toolchain.
- A reachable `nidoo-sound`, with at least one Sendspin player allowed in the Speakers sheet (or in Nidoo). The default address is `192.168.1.91:4953`; set `MUSIC_NIDOO_SOUND` if yours is elsewhere.

## Run

```sh
cargo run --release
```

Open `http://<this-mac's-ip>:8082` on a phone or laptop on the same network.

**TV.** Open `http://<this-mac's-ip>:8082/lyrics` to go straight to Now playing with the lyrics shown. This big-screen view has a smaller cover, which leaves more room for the lyrics. Save it as a bookmark or shortcut in the TV browser. The pill in the bottom-right corner makes the lyrics bigger or smaller; the size is saved on the TV. The TV remote works too: OK plays or pauses, left and right go to the previous or next song, up and down (or channel +/−) change the text size. Some TV browsers keep the arrows for their own pointer; there, the colour keys play the music (red previous, green pause, yellow play, blue next). If your remote does something else, **Set up your remote** (it opens the first time, then from the remote icon in the pill) asks for each button in turn and saves them on the TV.

**Install on Android.** Chrome installs a web app only from a secure address, and Pinson serves plain HTTP, so on an Android phone Chrome needs to be told to trust it first:

1. In Chrome on the phone, open `chrome://flags/#unsafely-treat-insecure-origin-as-secure`.
2. Set it to **Enabled** and type `http://<this-mac's-ip>:8082` in the box.
3. Tap **Relaunch**.
4. Open Pinson, then menu ⋮ → **Install app**.

The flag applies only to the address you type.

Your data lives in `pinson.db`. An existing `favorites.json` or `playlists.json` is imported on the first start. The Health page's Backup card downloads your favorites, playlists and play history as one JSON file. Restoring that file on any Pinson adds what is missing and never removes anything.

**Nightly copies.** Once a day Pinson writes a full copy of `pinson.db` to `backups/pinson-YYYYMMDD.db` next to it (`data/backups/` with Docker) and keeps the last 7. `MUSIC_BACKUP_KEEP` changes how many; `0` turns them off. At startup Pinson checks `pinson.db` with SQLite's `PRAGMA quick_check`. If the file is damaged, the Health page shows it in its Database card with the day of the newest copy, the error log has it too, and nightly copies stop until the check passes, so a damaged file never pushes the good copies out.

**Restore from a nightly copy.** Everything since the copy was written is lost. If Pinson still runs, first download a backup from the Health page's Backup card, then restore that file once the copy is back: it adds what is missing. Stop Pinson (`docker compose stop pinson` with Docker). Then, in the folder that holds `pinson.db` (`data/` with Docker):

```sh
mkdir -p damaged && mv pinson.db pinson.db-wal pinson.db-shm damaged/ 2>/dev/null
cp backups/pinson-20261209.db pinson.db   # pick the day you want
```

Start Pinson again. Moving `pinson.db-wal` and `pinson.db-shm` away matters: they belong to the old file, and SQLite could apply them to the copy.

**Autoplay.** Suggestions come from the YouTube Music radio of the last song in the queue (the playing song if nothing is queued). Songs already queued or among your last 50 plays are left out. For variety, the radio is reordered each time it loads: songs you have not heard in your last 500 plays come first, the order is shuffled but still favours the radio's top songs, and the same artist does not play twice in a row when another can go between (starting with the artist of the song the radio is for). So starting the same song does not lead to the same songs every time. When the queue ends, the first suggestion plays. The Autoplay switch in Up next turns this on or off; the choice is stored in `pinson.db`. It is on by default.

**Crossfade.** The Crossfade row in Up next sets how long one song blends into the next: Off, 3, 6 or 12 s. It is 6 s by default and is stored in `pinson.db`. Chromecast, UPnP and browser outputs play songs without crossfade, so the row is greyed out on them.

**Bass and treble.** The Bass and Treble rows in Up next boost or cut the low and high end by up to 6 dB, on every output, from the song already playing. A boost turns the rest of the song down rather than making it clip, so it also sounds a little quieter. Both are flat by default and stored in `pinson.db`.

**Repeat.** The Repeat button cycles Off, All and One: All loops the songs you queued, One plays the current song again. The choice is stored in `pinson.db`.

**Mixes.** Home shows up to 6 mixes. Each one is the YouTube Music radio of a seed song, cut to 25 songs. Seeds are the songs you played recently, with different artists first, and your favorites fill in when there is not enough history. A radio that fails or is empty is skipped. Radios are kept for 3 hours.

**Smart playlists.** The Library page lists playlists that build themselves from what you play: On repeat (2 or more plays in the last 30 days), Forgotten favorites (favorites not played in 90 days) and Heard once (played once, over 2 weeks ago). A list with fewer than 5 songs is hidden.

To try the page without speakers, add `--engine log`. Songs do not play, and they do not advance on their own. Skip still works.

## Run on Linux with Docker

Pinson can run next to `nidoo-sound` on a Linux host. The image brings its own `yt-dlp`, `ffmpeg` and `deno`; the host only needs Docker with Compose.

```sh
git clone https://github.com/Gekkotron/Pinson.git && cd Pinson
mkdir -p data
cp .env.example data/.env   # then fill it in
docker compose up -d --build
```

`pinson.db` and `.env` live in `data/`, which is git-ignored. Saved favorites (when you turn on "Keep on the server") go to `data/offline/`; `MUSIC_OFFLINE_MAX_GB` caps their size. To move an existing library, stop Pinson and copy `pinson.db` into `data/`. The container uses the host's network, so Pinson answers on the host's port 8082, and `127.0.0.1` reaches a broker or `nidoo-sound` running on the same host.

Pinson upgrades the SQLite database on startup. Playlists, favorites and play history share song records. Each song can store a YouTube video ID, a local file reference, or both. File references for saved favorites are relative to the configured offline directory and are rebuilt from the cache on startup.

At startup Pinson logs one `settings:` line with the bind address, port, output, database, offline folder and MQTT broker (the MQTT password shows as `***`). It then checks its setup. If the database folder is not writable, it stops with one error line naming the folder. If the offline folder is not writable, or `ffmpeg` or `yt-dlp` does not run, it starts anyway and shows a warning in the log and on the Health page.

`docker ps` shows whether Pinson is `(healthy)`. If it hangs (the database or the player stops answering), it exits after about 90 s and Docker starts it again; see `GET /healthz` in [docs/api.md](docs/api.md).

Logs: `docker compose logs -f pinson`. Update: `./update.sh` pulls the latest code, rebuilds the image and restarts Pinson, which stops the song that is playing; `./update.sh --no-pull` rebuilds the code already checked out. The Health page then shows the new commit, and a page left open says "Pinson was updated" with a Reload button. A plain `docker compose up -d --build` shows the commit as "dev" unless you set `GIT_SHA`. The Health page can update yt-dlp without a rebuild: updates land in `data/yt-dlp` and survive rebuilds. When YouTube breaks playback, raise `YT_DLP_VERSION` in the `Dockerfile` and run `./update.sh`.

## Configuration

Every flag has a matching `MUSIC_*` environment variable. If both are set, the flag wins. Run `cargo run --release -- --help` for the same list.

You can also put these variables in a `.env` file in the folder you start Pinson from. Copy `.env.example` to get started. `.env` is git-ignored, so the MQTT password stays out of the repo. A variable already set in the shell wins over `.env`, and a flag wins over both.

| Flag | Env var | Default | Meaning |
|---|---|---|---|
| `--bind` | `MUSIC_BIND` | `0.0.0.0` | Address to listen on. |
| `--port` | `MUSIC_PORT` | `8082` | Port for the web page and the API. |
| `--picore-api-url` | `MUSIC_PICORE_API_URL` | unset | Base URL of a [Picore](https://github.com/pyrou/picore) instance for animated Apple Music covers. When unset, static covers are used. |
| `--yt-dlp` | `MUSIC_YT_DLP` | `yt-dlp` | Path to the `yt-dlp` executable. |
| `--ffmpeg` | `MUSIC_FFMPEG` | `ffmpeg` | Path to the `ffmpeg` executable. |
| `--cookies-from-browser` | `MUSIC_COOKIES_FROM_BROWSER` | unset | Passed to `yt-dlp` as `--cookies-from-browser`, for example `firefox`. |
| `--cookies-file` | `MUSIC_COOKIES_FILE` | unset | Passed to `yt-dlp` as `--cookies`. Netscape cookie file. |
| `--yt-clients` | `MUSIC_YT_CLIENTS` | `visionos` | YouTube clients `yt-dlp` asks for the stream (its `player_client`), comma-separated. `visionos` starts songs about 5 s sooner: the default clients get a pre-roll ad, and `yt-dlp` waits for it. A song that fails with these is retried with `yt-dlp`'s default. Set it empty to always use `yt-dlp`'s default. |
| `--yt-dlp-auto-update` | `MUSIC_YT_DLP_AUTO_UPDATE` | off | When YouTube playback breaks, update `yt-dlp` as the Health page would, without waiting for a tap. At most once every 6 hours. `1`, `true`, `yes` or `on` turn it on. |
| `--loudness` | `MUSIC_LOUDNESS` | `-14` | Target loudness in LUFS, from -30 to -5; `off` turns it off. Songs keep their own dynamics, and playback is about 4 to 6 dB quieter than without it. |
| `--offline-dir` | `MUSIC_OFFLINE_DIR` | `offline/` next to the database | Directory for cached favorites. Relative paths are resolved from the working directory. |
| `--offline-max-gb` | `MUSIC_OFFLINE_MAX_GB` | `20` | Most gigabytes of favorites kept on the server's disk when "Keep on the server" is on. When the saved songs reach it, downloading stops. `0` means no limit. Downloads also wait while the disk has under 2 GB free; the Health page shows both. |
| `--ytm-cookie-file` | `MUSIC_YTM_COOKIE_FILE` | unset | Browser cookie file for YouTube Music search. Use it if anonymous search fails. |
| `--engine` | `MUSIC_ENGINE` | unset: choose in the web app | Startup output: `nidoo` (speakers through nidoo-sound), `snapcast`, `chromecast`, `upnp`, `airplay`, `stream`, `local` (this computer's sound card) or `log` (log calls only, no sound). |
| `--db` | `MUSIC_DB` | `pinson.db` | SQLite file holding favorites, playlists, play history and settings. Relative paths are resolved from the working directory. |
| `--backup-keep` | `MUSIC_BACKUP_KEEP` | `7` | Nightly copies of the database kept in `backups/` next to it. `0` turns them off. See [Nightly copies](#run). |
| `--favorites-file` | `MUSIC_FAVORITES_FILE` | `favorites.json` | Old favorites file. Imported into the database once, then renamed to `favorites.json.imported`. |
| `--playlists-file` | `MUSIC_PLAYLISTS_FILE` | `playlists.json` | Old playlists file. Imported into the database once, then renamed to `playlists.json.imported`. |
| `--nidoo-sound` | `MUSIC_NIDOO_SOUND` | `192.168.1.91:4953` | `nidoo-sound` PCM input, as `host:port`. |
| `--nidoo-control` | `MUSIC_NIDOO_CONTROL` | `http://<host of --nidoo-sound>:4954` | `nidoo-sound` HTTP API, as `http://host:port`. Used for each speaker's volume and mute. |
| `--nidoo-player-url` | `MUSIC_NIDOO_PLAYER_URL` | `ws://<host of --nidoo-sound>:8927/sendspin` | `nidoo-sound`'s Sendspin player WebSocket, as `ws://host:port/path`. Browsers that play sound join it. |
| `--nidoo-latency-ms` | `MUSIC_NIDOO_LATENCY_MS` | `750` | Delay from a written byte to the speakers, in ms. Covers `nidoo-sound`'s buffer and lead. |
| `--snapcast` | `MUSIC_SNAPCAST` | a snapserver found by mDNS (port 4953), else `127.0.0.1:4953` | The snapserver tcp source Pinson writes PCM to, as `host:port`. |
| `--snapcast-control` | `MUSIC_SNAPCAST_CONTROL` | `<host of --snapcast>:1705` | snapserver's JSON-RPC control port, as `host:port`. Used for each client's volume and mute. |
| `--snapcast-latency-ms` | `MUSIC_SNAPCAST_LATENCY_MS` | `1200` | Delay from a written byte to the speakers, in ms. Covers snapserver's buffer (1000 ms by default) and Pinson's 200 ms lead. |
| `--chromecast` | `MUSIC_CHROMECAST` | unset: pick one in the web app | Chromecast to play on: its name, its Cast id or `host:port`. Used with `--engine chromecast`. |
| `--upnp` | `MUSIC_UPNP` | unset: pick one in the web app | UPnP/DLNA renderer to play on: its friendly name, its UDN (with or without `uuid:`) or its description URL (`http://host:port/path.xml`). Used with `--engine upnp`. |
| `--airplay` | `MUSIC_AIRPLAY` | unset: pick one in the web app | AirPlay speaker to play on: its name, its id (the MAC address, such as `0A1B2C3D4E5F`) or `host[:port]`. A bare host is tried on port 7000 (AirPlay 2), then 5000. Used with `--engine airplay`. |
| `--airplay-latency-ms` | `MUSIC_AIRPLAY_LATENCY_MS` | `2000` | Delay from a written byte to an AirPlay speaker's output, in ms (500 to 5000). Pause, skip and seek are heard after about this long. |
| `--public-url` | `MUSIC_PUBLIC_URL` | the address facing the device | Where Cast and UPnP devices reach Pinson, as `http://` or `https://`. Set it when Pinson is behind a proxy or another address. |
| `--allowed-hosts` | `MUSIC_ALLOWED_HOSTS` | unset | Host names Pinson answers on besides IP addresses, `localhost`, `.local` names and the host of `MUSIC_PUBLIC_URL`, comma-separated (for example `music.example,nas`). Requests to any other name get 403, which stops DNS rebinding. Set it when you open Pinson by a name such as `nas` or through a proxy. |
| `--stream-latency-ms` | `MUSIC_STREAM_LATENCY_MS` | `1000` | How far behind the listener of `/stream.mp3` is assumed to be, in ms. Only moves the progress bar. |
| `--mqtt-broker` | `MUSIC_MQTT_BROKER` | unset: MQTT off | MQTT broker, as `host[:port]`. The port defaults to `1883`. |
| `--mqtt-user` | `MUSIC_MQTT_USER` | unset | MQTT user name, if the broker needs one. |
| `--mqtt-password` | `MUSIC_MQTT_PASSWORD` | unset | MQTT password, if the broker needs one. Optional. Never logged. Prefer the env var: a flag shows in `ps`. Needs `--mqtt-user`. |
| `--mqtt-discovery-prefix` | `MUSIC_MQTT_DISCOVERY_PREFIX` | `homeassistant` | Home Assistant MQTT discovery prefix. |
| `--mqtt-root` | `MUSIC_MQTT_ROOT` | `pinson` | Topic root for Pinson's state, commands and status. |

**Upgrading:** Pinson no longer plays through nidoo-sound unless told to: set `MUSIC_ENGINE=nidoo` to keep the old behaviour. There is no `MUSIC_ENGINE=browser`; to play in a browser tab, pick **This device** in the app.

Logging uses `RUST_LOG`. The default is `info`. For more detail, try `RUST_LOG=debug cargo run --release`.

## Troubleshooting

**Songs fail, or you see "Skipped ..." notices.**
YouTube changes often. When the app shows "YouTube playback is broken", tap it and update yt-dlp on the Health page. Outside Docker you can also update `yt-dlp` yourself:

```sh
brew upgrade yt-dlp
```

**Premium-only or age-restricted tracks fail.**
Pass your browser cookies to `yt-dlp`:

```sh
cargo run --release -- --cookies-from-browser firefox
```

You can also use a cookie file with `--cookies-file <path>`.

**Search fails (HTTP 502, "search failed").**
Retry first. If anonymous search is blocked, export a browser cookie file and start the server with `--ytm-cookie-file <path>`.

**No sound.**

1. Check that `nidoo-sound` is reachable:

   ```sh
   nc -z 192.168.1.91 4953
   ```

2. Check that the speaker is allowed (Speakers sheet, under Waiting, or in Nidoo).
3. Look at the server log for `nidoo-sound: ... retrying`.

**The progress bar runs ahead when a song starts.**
This lasts 1 to 3 seconds while the song loads. It corrects itself.

## Themes

The app has three themes, chosen with the **Theme** button (sidebar on a laptop, Home header on a phone) and saved on each device: **Crépuscule** (dark, the default), **Matin** (light paper) and **Ciel** (sky blue). To add one, add an entry to `THEMES` in `web/js/theme.js`, a `[data-theme="<id>"]` block in `web/css/themes.css`, and the same id in the inline script of `web/index.html`.

## Multi-room without the Nidoo hub

You can run Pinson and `nidoo-sound` with no Nidoo hub at all.

1. Start `nidoo-sound` on its own. If Pinson runs on another machine, set `NIDOO_SOUND_HTTP_BIND=0.0.0.0` so Pinson can reach it.
2. In Pinson, choose the Nidoo output and enter the `nidoo-sound` address.
3. Add speakers: a music-only ESP32 board, or turn on "Also play on this device" in the Speakers sheet.
4. Each new speaker appears under **Waiting** in the Speakers sheet. Press **Allow** and it plays with the others.

Details are in the [Nidoo docs](https://github.com/Gekkotron/Nidoo/blob/main/docs/users/sound-without-the-hub.md).

## Nidoo (MQTT)

Pinson can be a media player for the Nidoo home hub: start it with `--mqtt-broker <host[:port]>` and the hub shows what is playing, tinted with the cover colour, and can play, pause, skip and "play <something>" by voice. It also publishes its outputs and playlists, and accepts a `play_playlist` command (playlist, shuffle, output, fade-in) so the hub can ring a wake-up alarm: an unknown playlist or output falls back to the Favorites or the current output. It uses Home Assistant-style MQTT discovery. Without a broker, MQTT stays off. Topics, payloads and commands are in [docs/api.md](docs/api.md#mqtt).

## AI assistant (MCP)

Pinson has an MCP endpoint, `POST /mcp`, so an AI assistant can look at what you listen to, search for songs, build playlists and control playback. Ask it for "a playlist of my most played songs this month" and it creates one. The Health page has a "Connect an AI assistant" card with the address to copy.

Add it to Claude Code or Codex, with Pinson's address in place of `<pinson-address>`:

```sh
claude mcp add --transport http pinson http://<pinson-address>:8082/mcp
codex mcp add pinson --url http://<pinson-address>:8082/mcp
```

Works from a computer on the same network as Pinson. The Claude phone and web apps cannot reach it.

Pinson has no sign-in, so anyone on the network can use the endpoint. Requests from a web page (any request with an `Origin` header) are refused.

The assistant gets 15 tools.

Listening:

- `recent_plays`: what you played, newest first, with an optional text filter.
- `listening_stats`: play counts, listening time, top songs, top artists and plays by hour, for a week, month, year or all time.
- `search_songs`: find songs by title and artist.

Playlists:

- `list_playlists`: your playlists.
- `get_playlist`: one playlist with its songs.
- `create_playlist`: make a playlist from songs.
- `add_to_playlist`: append songs to a playlist.
- `rename_playlist`: rename a playlist.

Playback:

- `now_playing`: what is playing and what is up next.
- `play`: play a playlist or some songs now, optionally shuffled. This replaces the queue.
- `add_to_queue`: queue songs next or at the end.
- `pause`, `resume`, `skip`, `previous`.

Songs are passed by ID only, and an ID must be one Pinson has seen: a song you played, favorited or put in a playlist, or one `search_songs` or `now_playing` returned since the server started. An unknown ID fails the whole call and nothing changes. Songs and artists you hid are left out of `recent_plays` and `listening_stats`. The assistant cannot delete playlists or songs, seek, change the volume or choose the output. Details are in [docs/api.md](docs/api.md#mcp).

## Tests

```sh
cargo test
TZ=Europe/Paris node --test 'tests/web/*.test.mjs'   # web logic (Recently played day grouping)
```

CI also fails a pull request on formatting or lint drift, and on a crate with a known advisory:

```sh
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings          # also with --no-default-features
cargo deny check advisories                        # ignored advisories are listed in deny.toml
```

## API

For app developers, see [docs/api.md](docs/api.md) for the HTTP routes, the WebSocket and MQTT.

## License

MIT, see [LICENSE](LICENSE). The fonts in `web/fonts/` (Nunito, Fraunces, Inter, Quicksand) are under the SIL Open Font License, with their license files next to them.

Pinson is a personal project, not affiliated with or endorsed by YouTube or Google. It plays music through `yt-dlp`; using it may go against YouTube's terms of service, so use it for your own listening at home.
