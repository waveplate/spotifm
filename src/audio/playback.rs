use crate::handlers::helpers::is_valid_playlist_name;
use crate::models::{ActivePlaylistResponse, Command, NowPlaying, PlaylistAddResult, TrackItem};
use crate::state::AppState;
use crate::Cli;
use librespot::core::spotify_id::SpotifyId;
use librespot::core::SpotifyUri;
use librespot::playback::audio_backend::Sink;
use librespot::playback::mixer::NoOpVolume;
use librespot::playback::player::{Player, PlayerEvent};
use serde::{Deserialize, Serialize};

use std::{
    collections::{HashSet, VecDeque},
    fs::{File, OpenOptions},
    io::{BufReader, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};
use tokio::sync::mpsc::UnboundedReceiver;

/// Save the in-memory playlist back to disk (if a file was given).
fn save_playlist(pl: &[TrackItem], playlist_file: &Option<PathBuf>) {
    if let Some(path) = playlist_file {
        if let Err(e) = (|| -> std::io::Result<()> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(path)?;
            let data = serde_json::to_vec_pretty(pl)?;
            f.write_all(&data)?;
            println!("[Playback] Saved {} tracks to {}", pl.len(), path.display());
            Ok(())
        })() {
            eprintln!("[Playback] ⚠️ Could not save to {}: {}", path.display(), e);
        }
    }
}

pub(crate) fn parse_playlist(reader: impl std::io::Read) -> serde_json::Result<Vec<TrackItem>> {
    let mut tracks: Vec<TrackItem> = serde_json::from_reader(reader)?;
    for track in &mut tracks {
        track.queue_idx = None;
    }
    Ok(tracks)
}

fn peek_next<'a>(
    queue: &'a VecDeque<TrackItem>,
    playlist: &'a [TrackItem],
    playlist_idx: usize,
) -> Option<&'a TrackItem> {
    queue
        .front()
        .or_else(|| playlist.get(playlist_idx % playlist.len().max(1)))
}

fn take_next(
    queue: &mut VecDeque<TrackItem>,
    playlist: &[TrackItem],
    playlist_idx: &mut usize,
) -> Option<TrackItem> {
    if let Some(track) = queue.pop_front() {
        return Some(track);
    }
    let index = *playlist_idx % playlist.len().max(1);
    let track = playlist.get(index)?;
    *playlist_idx = index + 1;
    Some(track.clone())
}

pub(crate) fn get_playlist_dir(default_path: &Option<PathBuf>) -> PathBuf {
    let base_dir = if let Some(path) = default_path {
        if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            path.parent()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."))
        } else {
            path.clone()
        }
    } else {
        PathBuf::from("playlists")
    };

    let _ = std::fs::create_dir_all(&base_dir);
    base_dir
}

/// Helper function to resolve the target playlist file path by name.
pub(crate) fn get_playlist_path(name: &str, default_path: &Option<PathBuf>) -> PathBuf {
    if name.eq_ignore_ascii_case("default") {
        if let Some(path) = default_path {
            return path.clone();
        }
    }

    let base_dir = get_playlist_dir(default_path);
    base_dir.join(format!("{}.json", name))
}

pub(crate) fn list_playlist_names(default_path: &Option<PathBuf>) -> Result<Vec<String>, String> {
    let playlist_dir = get_playlist_dir(default_path);
    let default_path_canonical = default_path
        .as_ref()
        .map(|path| path.canonicalize().unwrap_or_else(|_| path.clone()));

    let mut names = std::collections::BTreeSet::new();
    names.insert("default".to_string());

    let entries = std::fs::read_dir(&playlist_dir).map_err(|e| {
        format!(
            "Failed to list playlists in {}: {}",
            playlist_dir.display(),
            e
        )
    })?;

    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read playlist directory entry: {}", e))?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }

        let canonical_path = path.canonicalize().unwrap_or_else(|_| path.clone());
        if default_path_canonical
            .as_ref()
            .is_some_and(|default_path| *default_path == canonical_path)
        {
            names.insert("default".to_string());
            continue;
        }

        if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
            names.insert(stem.to_string());
        }
    }

    Ok(names.into_iter().collect())
}

/// Helper function to get the current active playlist name.
fn get_active_playlist_name(
    current_path: &Option<PathBuf>,
    default_path: &Option<PathBuf>,
) -> String {
    if let Some(path) = current_path {
        if let Some(gp) = default_path {
            if path == gp {
                "default".to_string()
            } else {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("default")
                    .to_string()
            }
        } else {
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("default")
                .to_string()
        }
    } else {
        "default".to_string()
    }
}

fn build_now_playing(
    track: Option<&TrackItem>,
    status: &str,
    position_ms: Option<u32>,
    track_duration_ms: Option<u32>,
    listeners: u32,
    active_playlist: String,
) -> NowPlaying {
    if let Some(track) = track {
        NowPlaying {
            status: status.to_string(),
            track_id: Some(track.track_id.clone()),
            track_name: track.track_name.clone(),
            artists: track.artists.clone(),
            artist_ids: track.artist_ids.clone(),
            album_id: track.album_id.clone(),
            album_name: track.album_name.clone(),
            track_duration_ms,
            position_ms,
            listeners,
            active_playlist: Some(active_playlist),
            cover_url: track.cover_url.clone(),
        }
    } else {
        NowPlaying {
            status: status.to_string(),
            track_id: None,
            track_name: "".into(),
            artists: Vec::new(),
            artist_ids: Vec::new(),
            album_id: None,
            album_name: None,
            track_duration_ms: None,
            position_ms,
            listeners,
            active_playlist: Some(active_playlist),
            cover_url: None,
        }
    }
}

fn save_playback_json(path: &Path, value: &(impl Serialize + ?Sized), description: &str) {
    let temporary = path.with_extension("tmp");
    let result = (|| -> std::io::Result<()> {
        let data = serde_json::to_vec_pretty(value)?;
        std::fs::write(&temporary, data)?;
        std::fs::rename(&temporary, path)
    })();
    if let Err(error) = result {
        eprintln!(
            "[Playback] Could not save {description} to {}: {error}",
            path.display()
        );
    }
}

fn save_queue(queue: &VecDeque<TrackItem>, path: &Path) {
    save_playback_json(path, queue, "queue");
}

#[derive(Deserialize, Serialize)]
struct PlaylistResume {
    name: String,
    next_track_id: Option<String>,
}

fn load_playlist_file(path: &Path) -> std::io::Result<Vec<TrackItem>> {
    Ok(parse_playlist(BufReader::new(File::open(path)?))?)
}

fn restore_playlist(
    resume_path: &Path,
    default_path: &Option<PathBuf>,
) -> (Option<PathBuf>, Vec<TrackItem>, usize) {
    if let Ok(data) = std::fs::read(resume_path) {
        if let Ok(resume) = serde_json::from_slice::<PlaylistResume>(&data) {
            if is_valid_playlist_name(&resume.name) {
                let path = get_playlist_path(&resume.name, default_path);
                if let Ok(tracks) = load_playlist_file(&path) {
                    let idx = resume
                        .next_track_id
                        .and_then(|id| tracks.iter().position(|track| track.track_id == id))
                        .unwrap_or(0);
                    return (Some(path), tracks, idx);
                }
                eprintln!("[Playback] Could not restore playlist '{}'", resume.name);
            }
        }
    }
    let tracks = default_path
        .as_deref()
        .and_then(|path| load_playlist_file(path).ok())
        .unwrap_or_default();
    (default_path.clone(), tracks, 0)
}

fn save_playlist_resume(
    resume_path: &Path,
    current_path: &Option<PathBuf>,
    default_path: &Option<PathBuf>,
    playlist: &[TrackItem],
    playlist_idx: usize,
) {
    let next_track_id = playlist
        .get(playlist_idx % playlist.len().max(1))
        .map(|track| track.track_id.clone());
    let resume = PlaylistResume {
        name: get_active_playlist_name(current_path, default_path),
        next_track_id,
    };
    save_playback_json(resume_path, &resume, "active playlist position");
}

fn playlist_index_after_edit(old: &[TrackItem], new: &[TrackItem], idx: usize) -> usize {
    let start = idx % old.len().max(1);
    let positions: std::collections::HashMap<_, _> = new
        .iter()
        .enumerate()
        .rev()
        .map(|(index, track)| (track.track_id.as_str(), index))
        .collect();
    old[start..]
        .iter()
        .chain(&old[..start])
        .find_map(|track| positions.get(track.track_id.as_str()).copied())
        .unwrap_or(0)
}

fn reorder_active_playlist<T>(
    playlist: &mut [TrackItem],
    playlist_idx: &mut usize,
    reorder: impl FnOnce(&mut [TrackItem]) -> T,
) -> T {
    let next_id = playlist
        .get(*playlist_idx % playlist.len().max(1))
        .map(|track| track.track_id.clone());
    let result = reorder(playlist);
    if let Some(next_id) = next_id {
        *playlist_idx = playlist
            .iter()
            .position(|track| track.track_id == next_id)
            .unwrap_or(0);
    }
    result
}

fn insert_requested_tracks(
    playlist: &mut Vec<TrackItem>,
    playlist_idx: usize,
    mut tracks: Vec<TrackItem>,
) -> usize {
    let ids: HashSet<_> = tracks.iter().map(|track| track.track_id.as_str()).collect();
    let insert_at = playlist
        .iter()
        .take(playlist_idx)
        .filter(|track| !ids.contains(track.track_id.as_str()))
        .count();
    playlist.retain(|track| !ids.contains(track.track_id.as_str()));
    for track in &mut tracks {
        track.queue_idx = None;
    }
    playlist.splice(insert_at..insert_at, tracks);
    insert_at
}

fn load_queue(path: &Path, default_playlist_path: &Option<PathBuf>) -> VecDeque<TrackItem> {
    match File::open(path) {
        Ok(file) => match serde_json::from_reader(BufReader::new(file)) {
            Ok(queue) => return queue,
            Err(error) => eprintln!(
                "[Playback] Could not parse queue at {}: {error}",
                path.display()
            ),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut queue = VecDeque::new();
            let names = list_playlist_names(default_playlist_path).unwrap_or_else(|error| {
                eprintln!("[Playback] Could not look for legacy queued tracks: {error}");
                Vec::new()
            });
            // A legacy queue marker could belong to an existing playlist entry. Keep
            // the saved entries and import their pending queue positions only once.
            let names = std::iter::once("default").chain(
                names
                    .iter()
                    .map(String::as_str)
                    .filter(|name| *name != "default"),
            );
            for name in names {
                let playlist_path = get_playlist_path(name, default_playlist_path);
                if let Ok(file) = File::open(playlist_path) {
                    if let Ok(mut tracks) =
                        serde_json::from_reader::<_, Vec<TrackItem>>(BufReader::new(file))
                    {
                        tracks.retain(|track| track.queue_idx.is_some());
                        tracks.sort_by_key(|track| track.queue_idx);
                        queue_tracks(&mut queue, tracks);
                    }
                }
            }
            save_queue(&queue, path);
            return queue;
        }
        Err(error) => eprintln!(
            "[Playback] Could not read queue at {}: {error}",
            path.display()
        ),
    }
    VecDeque::new()
}

fn sort_string(value: &str) -> String {
    value.to_ascii_lowercase()
}

fn sort_optional_string(value: Option<&str>) -> String {
    value.map(sort_string).unwrap_or_default()
}

fn primary_artist_sort_key(track: &TrackItem) -> String {
    sort_optional_string(track.artists.first().map(String::as_str))
}

fn sort_playlist_tracks(playlist: &mut [TrackItem], by: &str) -> Result<(), String> {
    match by {
        "artist" => {
            playlist.sort_by_key(|track| {
                (
                    primary_artist_sort_key(track),
                    sort_optional_string(track.album_name.as_deref()),
                    sort_string(&track.track_name),
                    track.track_id.clone(),
                )
            });
        }
        "album" => {
            playlist.sort_by_key(|track| {
                (
                    track.album_name.is_none(),
                    sort_optional_string(track.album_name.as_deref()),
                    sort_string(&track.track_name),
                    primary_artist_sort_key(track),
                    track.track_id.clone(),
                )
            });
        }
        "playlist" => {
            playlist.sort_by_key(|track| {
                (
                    track.playlist_name.is_none(),
                    sort_optional_string(track.playlist_name.as_deref()),
                    sort_optional_string(track.playlist_id.as_deref()),
                    primary_artist_sort_key(track),
                    sort_optional_string(track.album_name.as_deref()),
                    sort_string(&track.track_name),
                    track.track_id.clone(),
                )
            });
        }
        _ => {
            return Err(format!(
                "Invalid sort key '{}'. Expected artist, album, or playlist",
                by
            ));
        }
    }

    Ok(())
}

fn queue_tracks(queue: &mut VecDeque<TrackItem>, tracks: Vec<TrackItem>) {
    let mut ids: HashSet<_> = queue.iter().map(|track| track.track_id.clone()).collect();
    let mut next_idx = queue
        .back()
        .and_then(|track| track.queue_idx)
        .map_or(0, |idx| idx + 1);
    for mut track in tracks {
        if ids.insert(track.track_id.clone()) {
            track.queue_idx = Some(next_idx);
            queue.push_back(track);
            next_idx += 1;
        }
    }
}

fn select_previous_library(
    playlist: &[TrackItem],
    current: Option<&TrackItem>,
    playlist_idx: usize,
    steps: usize,
) -> Option<(usize, TrackItem)> {
    let len = playlist.len();
    if len == 0 {
        return None;
    }

    let base_idx = current
        .filter(|track| track.queue_idx.is_none())
        .and_then(|cur| {
            playlist
                .iter()
                .position(|item| item.track_id == cur.track_id)
        })
        .unwrap_or_else(|| playlist_idx % len);
    let target_idx = (base_idx + len - (steps % len)) % len;
    let item = &playlist[target_idx];

    println!(
        "[Playback] Previous from library #{}: '{}'",
        target_idx, item.track_name
    );

    Some((target_idx + 1, item.clone()))
}

#[derive(Default)]
struct PlaybackRequest {
    track: Option<SpotifyUri>,
    pending_loads: usize,
    id: Option<u64>,
}

impl PlaybackRequest {
    fn load(&mut self, player: &Player, uri: SpotifyUri) {
        self.pending_loads += 1;
        self.track = Some(uri.clone());
        player.load(uri, true, 0);
        player.play();
    }

    fn acknowledge_load(&mut self, id: u64) {
        self.pending_loads = self.pending_loads.saturating_sub(1);
        self.id = Some(id);
    }

    fn is_current(&self, id: u64, track: &SpotifyUri) -> bool {
        // A failed preload can report Unavailable with the active request ID.
        self.pending_loads == 0 && self.id == Some(id) && self.track.as_ref() == Some(track)
    }
}

fn new_streaming_sink(state: &Arc<AppState>) -> Box<dyn Sink> {
    if state.player_cfg.passthrough {
        Box::new(
            crate::audio::stream_manager::PassthroughOggStreamingSink::new(
                state.tx_mp3.clone(),
                state.stream_headers.clone(),
                state.playback_timeline.clone(),
                state.ogg_page_index.clone(),
                state.total_samples.clone(),
            ),
        )
    } else {
        Box::new(crate::audio::stream_manager::GstreamerStreamingSink::new(
            state.tx_pcm.clone(),
            state.playback_timeline.clone(),
        ))
    }
}

/// This task drives the actual LibreSpot player and reacts to commands & end-of-track.
pub async fn playback_manager(
    mut cmd_rx: UnboundedReceiver<Command>,
    cli: Cli,
    state: Arc<AppState>,
) {
    if state.player_cfg.passthrough {
        println!("[Playback] Initializing with Ogg/Vorbis passthrough streaming backend.");
    } else {
        println!("[Playback] Initializing with GStreamer streaming backend.");
    }
    let state_for_sink = state.clone();
    let mut player = Player::new(
        state.player_cfg.clone(),
        state.session.lock().unwrap().clone(),
        Box::new(NoOpVolume),
        move || new_streaming_sink(&state_for_sink),
    );

    // ——— Fix: open two independent event channels ———
    let mut ev_rx = player.get_player_event_channel();

    println!("[Playback] Player ready.");

    let default_playlist_path = state.playlist_file.clone();
    let playlist_dir = get_playlist_dir(&default_playlist_path);
    let queue_path = playlist_dir.join(".queue");
    let resume_path = playlist_dir.join(".active-playlist");
    let mut queue = load_queue(&queue_path, &default_playlist_path);
    let (mut current_playlist_path, mut playlist, mut playlist_idx) =
        restore_playlist(&resume_path, &default_playlist_path);
    let persist_resume = |path: &Option<PathBuf>, tracks: &[TrackItem], idx| {
        save_playlist_resume(&resume_path, path, &default_playlist_path, tracks, idx);
    };
    let mut current: Option<TrackItem> = None;
    let mut next_preload: Option<SpotifyUri> = None;
    let mut playback_request = PlaybackRequest::default();

    // **New**: track consecutive unavailable tracks to detect session corruption or outages
    let mut consecutive_unavailable_count = 0;

    // **New**: store the duration of the current track (in ms)
    let mut current_track_duration_ms: Option<u32> = None;

    // **New**: high-precision WebSocket synced lyrics variables
    let mut position_ms_offset: u32 = 0;
    let mut start_instant: Option<Instant> = None;
    let mut track_start_samples: Option<u64> = None;
    let mut position_track_id: Option<String> = None;
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(cli.lyrics_interval));
    let lyrics_http = crate::lyrics::http_client();
    let lyrics_cache_dir = crate::cache_paths::spotifm_cache_dir(cli.playlist_path.as_deref())
        .join("lyrics")
        .join("lrclib");
    let (lyrics_tx, mut lyrics_rx) =
        tokio::sync::mpsc::unbounded_channel::<(u64, String, crate::models::LyricsMessage)>();
    let mut lyrics_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut lyrics_generation = 0u64;
    let mut lyrics_track_id: Option<String> = None;

    // initial play
    if let Some(item) = take_next(&mut queue, &playlist, &mut playlist_idx) {
        if item.queue_idx.is_some() {
            save_queue(&queue, &queue_path);
        }
        if let Ok(sid) = SpotifyId::from_base62(&item.track_id) {
            println!("[Playback] Starting '{}'", item.track_name);
            if item.queue_idx.is_none() {
                persist_resume(&current_playlist_path, &playlist, playlist_idx);
            }
            state
                .playback_timeline
                .mark_next_buffer_as_track_start(item.track_id.clone());
            playback_request.load(&player, SpotifyUri::Track { id: sid });
            current = Some(item);
        }
    }

    loop {
        // Discard pending lookups as soon as a command selects a different
        // track, including before its TrackChanged event arrives.
        let selected_track_id = current.as_ref().map(|track| track.track_id.clone());
        if selected_track_id != lyrics_track_id {
            if let Some(task) = lyrics_task.take() {
                task.abort();
            }
            lyrics_generation += 1;
            lyrics_track_id = selected_track_id;
            let msg = if lyrics_track_id.is_some() {
                crate::models::LyricsMessage::NoLyrics
            } else {
                crate::models::LyricsMessage::Idle
            };
            *state.current_lyrics.lock().unwrap() = Some(msg.clone());
            let _ = state.tx_lyrics_ws.send(msg);
        }
        // preload next
        if let Some(item) = current
            .as_ref()
            .and_then(|_| peek_next(&queue, &playlist, playlist_idx))
        {
            if let Ok(id) = SpotifyId::from_base62(&item.track_id) {
                let uri = SpotifyUri::Track { id };
                if playback_request.track.as_ref() != Some(&uri)
                    && next_preload.as_ref() != Some(&uri)
                {
                    println!("[Playback] Preloading '{}'", item.track_name);
                    player.preload(uri.clone());
                    next_preload = Some(uri);
                }
            }
        } else {
            next_preload = None;
        }

        tokio::select! {
            Some((generation, track_id, msg)) = lyrics_rx.recv() => {
                if generation == lyrics_generation
                    && current.as_ref().is_some_and(|track| track.track_id == track_id)
                {
                    *state.current_lyrics.lock().unwrap() = Some(msg.clone());
                    let _ = state.tx_lyrics_ws.send(msg);
                }
            }
            // ——— High-precision WebSocket Sync Ticks ———
            _ = interval.tick() => {
                if let Some(start_time) = start_instant {
                    let elapsed = start_time.elapsed().as_millis() as u32;
                    let current_pos = position_ms_offset + elapsed;
                    let timeline_track_start = state.playback_timeline.current_track_start()
                        .and_then(|track_start| {
                            if position_track_id.as_deref() == Some(track_start.track_id.as_str()) {
                                Some(track_start.stream_sec)
                            } else {
                                None
                            }
                        });
                    let start_granule_sec = timeline_track_start.or_else(|| {
                        track_start_samples.map(|samples| samples as f64 / 44100.0)
                    });
                    let _ = state.tx_lyrics_ws.send(crate::models::LyricsMessage::Position {
                        position_ms: current_pos,
                        track_id: position_track_id.clone(),
                        start_granule_sec,
                        stream_origin_sec: None,
                    });
                }
            }

            // ——— Command handling ———
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(Command::QueueTracks { tracks, resp }) => {
                        println!("[CMD] Queue {} track(s)", tracks.len());
                        if let Some(first) = tracks.first().cloned() {
                            let old_len = queue.len();
                            queue_tracks(&mut queue, tracks);
                            if queue.len() != old_len {
                                save_queue(&queue, &queue_path);
                            }
                            let _ = resp.send(build_now_playing(
                                Some(&first),
                                "queued",
                                None,
                                None,
                                state.active_listener_count(),
                                get_active_playlist_name(&current_playlist_path, &default_playlist_path),
                            ));
                        } else {
                            let _ = resp.send(build_now_playing(
                                current.as_ref(),
                                if current.is_some() { "playing" } else { "idle" },
                                None,
                                current_track_duration_ms,
                                state.active_listener_count(),
                                get_active_playlist_name(&current_playlist_path, &default_playlist_path),
                            ));
                        }
                    }

                    Some(Command::SkipN { count, resp }) => {
                        println!("[CMD] SkipN {count}");
                        player.stop();

                        let mut final_item = None;
                        let old_queue_len = queue.len();
                        let old_playlist_idx = playlist_idx;

                        if count > 0 {
                            for _ in 0..count {
                                final_item = take_next(&mut queue, &playlist, &mut playlist_idx);
                                if final_item.is_none() {
                                    break;
                                }
                            }
                        } else if let Some((next_idx, item)) = select_previous_library(
                            &playlist,
                            current.as_ref(),
                            playlist_idx,
                            count.unsigned_abs() as usize,
                        ) {
                            playlist_idx = next_idx;
                            final_item = Some(item);
                        }

                        if queue.len() != old_queue_len {
                            save_queue(&queue, &queue_path);
                        }
                        if playlist_idx != old_playlist_idx {
                            persist_resume(&current_playlist_path, &playlist, playlist_idx);
                        }

                        if let Some(item) = final_item {
                            let sid = SpotifyId::from_base62(&item.track_id).unwrap();
                            let uri = SpotifyUri::Track { id: sid };
                            println!("[Playback] Skipping directly to '{}'", item.track_name);
                            current = Some(item.clone());
                            state
                                .playback_timeline
                                .mark_next_buffer_after_restart_as_track_start(
                                    item.track_id.clone(),
                                );
                            playback_request.load(&player, uri);
                            next_preload = None;

                            let _ = resp.send(build_now_playing(
                                Some(&item),
                                "playing",
                                Some(0),
                                None,
                                state.active_listener_count(),
                                get_active_playlist_name(
                                    &current_playlist_path,
                                    &default_playlist_path,
                                ),
                            ));
                        } else {
                            current = None;
                            *state.start_time.lock().unwrap() = None;
                            *state.position_ms.lock().unwrap() = None;
                            current_track_duration_ms = None;
                            position_ms_offset = 0;
                            start_instant = None;
                            track_start_samples = None;
                            position_track_id = None;
                            state.playback_timeline.clear();
                            next_preload = None;

                            let _ = resp.send(build_now_playing(
                                None,
                                "idle",
                                None,
                                None,
                                state.active_listener_count(),
                                get_active_playlist_name(
                                    &current_playlist_path,
                                    &default_playlist_path,
                                ),
                            ));
                        }
                    }

                    Some(Command::GetNowPlaying { resp }) => {
                        // Build the NowPlaying with duration from last TrackChanged
                        let np = build_now_playing(
                            current.as_ref(),
                            if current.is_some() { "playing" } else { "idle" },
                            None,
                            current_track_duration_ms,
                            state.active_listener_count(),
                            get_active_playlist_name(&current_playlist_path, &default_playlist_path),
                        );
                        let _ = resp.send(np);
                    }
                    Some(Command::BroadcastNowPlaying) => {
                        let elapsed = start_instant
                            .map(|start| start.elapsed().as_millis() as u32)
                            .unwrap_or(0);
                        let position_ms = if current.is_some() {
                            Some(position_ms_offset + elapsed)
                        } else {
                            None
                        };
                        let np = build_now_playing(
                            current.as_ref(),
                            if current.is_some() { "playing" } else { "idle" },
                            position_ms,
                            current_track_duration_ms,
                            state.active_listener_count(),
                            get_active_playlist_name(&current_playlist_path, &default_playlist_path),
                        );
                        let _ = state.tx_lyrics_ws.send(crate::models::WsMessage::NowPlaying(np));
                    }
                    Some(Command::GetPlaylist { resp }) => {
                        let _ = resp.send(playlist.clone());
                    }
                    Some(Command::GetActivePlaylist { resp }) => {
                        let active_name =
                            get_active_playlist_name(&current_playlist_path, &default_playlist_path);
                        let _ = resp.send(ActivePlaylistResponse {
                            name: active_name,
                            tracks: playlist.clone(),
                        });
                    }
                    Some(Command::GetQueue { resp }) => {
                        let _ = resp.send(queue.iter().cloned().collect());
                    }
                    Some(Command::GetNext { resp }) => {
                        let nxt = peek_next(&queue, &playlist, playlist_idx).map(|item| {
                            build_now_playing(
                                Some(item),
                                "next",
                                None,
                                None,
                                state.active_listener_count(),
                                get_active_playlist_name(
                                    &current_playlist_path,
                                    &default_playlist_path,
                                ),
                            )
                        });
                        let _ = resp.send(nxt);
                    }
                    Some(Command::RemoveQueueTrack { track_id, resp }) => {
                        println!("[CMD] Remove from queue: {}", track_id);
                        if let Some(pos) = queue.iter().position(|item| item.track_id == track_id) {
                            queue.remove(pos);
                            save_queue(&queue, &queue_path);
                            let _ = resp.send(Ok(queue.iter().cloned().collect()));
                        } else {
                            let _ = resp.send(Err("Track is not in the active transient queue".to_string()));
                        }
                    }
                    Some(Command::PlayPlaylistTrack { track_id, resp }) => {
                        println!("[CMD] Play active playlist track: {track_id}");

                        let Some(pos) = playlist.iter().position(|item| item.track_id == track_id) else {
                            let _ = resp.send(Err("Track is not in the active playlist".to_string()));
                            continue;
                        };
                        let item = playlist[pos].clone();
                        let Ok(sid) = SpotifyId::from_base62(&item.track_id) else {
                            let _ = resp.send(Err("Track has an invalid Spotify ID".to_string()));
                            continue;
                        };

                        player.stop();
                        playlist_idx = pos + 1;
                        persist_resume(&current_playlist_path, &playlist, playlist_idx);

                        current = Some(item.clone());
                        current_track_duration_ms = None;
                        position_ms_offset = 0;
                        start_instant = None;
                        track_start_samples = None;
                        position_track_id = None;
                        *state.start_time.lock().unwrap() = None;
                        *state.position_ms.lock().unwrap() = Some(0);
                        state
                            .playback_timeline
                            .mark_next_buffer_after_restart_as_track_start(item.track_id.clone());

                        playback_request.load(&player, SpotifyUri::Track { id: sid });
                        next_preload = None;

                        let _ = resp.send(Ok(build_now_playing(
                            Some(&item),
                            "playing",
                            Some(0),
                            None,
                            state.active_listener_count(),
                            get_active_playlist_name(
                                &current_playlist_path,
                                &default_playlist_path,
                            ),
                        )));
                    }
                    Some(Command::SwitchPlaylist { name, resp }) => {
                        let path = get_playlist_path(&name, &default_playlist_path);
                        if current_playlist_path.as_ref() == Some(&path) {
                            let _ = resp.send(Ok(playlist.clone()));
                            continue;
                        }
                        // 1) Save current playlist first
                        save_playlist(&playlist, &current_playlist_path);

                        // 2) Load new playlist
                        if !path.exists() {
                            let empty_playlist: Vec<TrackItem> = Vec::new();
                            save_playlist(&empty_playlist, &Some(path.clone()));
                            playlist = empty_playlist;
                            current_playlist_path = Some(path.clone());
                            playlist_idx = 0;
                            next_preload = None;
                            persist_resume(&current_playlist_path, &playlist, playlist_idx);
                            println!(
                                "[Playback] Created and switched to playlist '{}' at {}",
                                name,
                                path.display()
                            );
                            let _ = resp.send(Ok(playlist.clone()));
                        } else {
                            match std::fs::read_to_string(&path) {
                                Ok(content) => {
                                    match parse_playlist(content.as_bytes()) {
                                        Ok(new_pl) => {
                                            playlist = new_pl;
                                            current_playlist_path = Some(path.clone());
                                            playlist_idx = 0;
                                            next_preload = None; // Reset preload since playlist changed
                                            persist_resume(&current_playlist_path, &playlist, playlist_idx);
                                            println!("[Playback] Switched to playlist '{}' at {} with {} tracks", name, path.display(), playlist.len());
                                            let _ = resp.send(Ok(playlist.clone()));
                                        }
                                        Err(e) => {
                                            eprintln!("[Playback] Failed to deserialize playlist JSON: {}", e);
                                            let _ = resp.send(Err(format!("Invalid playlist file: {}", e)));
                                        }
                                    }
                                }
                                Err(e) => {
                                    eprintln!("[Playback] Failed to read playlist file: {}", e);
                                    let _ = resp.send(Err(format!("Failed to read playlist file: {}", e)));
                                }
                            }
                        }
                    }
                    Some(Command::ShufflePlaylist { name, resp }) => {
                        use rand::seq::SliceRandom;
                        let mut rng = rand::thread_rng();

                        if let Some(target_name) = name {
                            let path = get_playlist_path(&target_name, &default_playlist_path);
                            let is_current = if let Some(ref curr_path) = current_playlist_path {
                                path == *curr_path
                            } else {
                                false
                            };

                            if is_current {
                                reorder_active_playlist(&mut playlist, &mut playlist_idx, |tracks| tracks.shuffle(&mut rng));
                                save_playlist(&playlist, &current_playlist_path);
                                persist_resume(&current_playlist_path, &playlist, playlist_idx);
                                let _ = resp.send(Ok(playlist.clone()));
                            } else if !path.exists() {
                                let empty_playlist: Vec<TrackItem> = Vec::new();
                                save_playlist(&empty_playlist, &Some(path.clone()));
                                println!(
                                    "[Playback] Created playlist '{}' at {} during shuffle",
                                    target_name,
                                    path.display()
                                );
                                let _ = resp.send(Ok(empty_playlist));
                            } else {
                                match std::fs::read_to_string(&path) {
                                    Ok(content) => {
                                        match parse_playlist(content.as_bytes()) {
                                            Ok(mut target_pl) => {
                                                target_pl.shuffle(&mut rng);
                                                save_playlist(&target_pl, &Some(path.clone()));
                                                let _ = resp.send(Ok(target_pl));
                                            }
                                            Err(e) => {
                                                let _ = resp.send(Err(format!(
                                                    "Invalid playlist file: {}",
                                                    e
                                                )));
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        let _ = resp
                                            .send(Err(format!("Failed to read playlist file: {}", e)));
                                    }
                                }
                            }
                        } else {
                            reorder_active_playlist(&mut playlist, &mut playlist_idx, |tracks| tracks.shuffle(&mut rng));
                            save_playlist(&playlist, &current_playlist_path);
                            persist_resume(&current_playlist_path, &playlist, playlist_idx);
                            let _ = resp.send(Ok(playlist.clone()));
                        }
                    }
                    Some(Command::SortPlaylist { name, by, resp }) => {
                        if let Some(target_name) = name {
                            let path = get_playlist_path(&target_name, &default_playlist_path);
                            let is_current = if let Some(ref curr_path) = current_playlist_path {
                                path == *curr_path
                            } else {
                                false
                            };

                            if is_current {
                                match reorder_active_playlist(&mut playlist, &mut playlist_idx, |tracks| sort_playlist_tracks(tracks, &by)) {
                                    Ok(()) => {
                                        next_preload = None;
                                        save_playlist(&playlist, &current_playlist_path);
                                        persist_resume(&current_playlist_path, &playlist, playlist_idx);
                                        let _ = resp.send(Ok(playlist.clone()));
                                    }
                                    Err(e) => {
                                        let _ = resp.send(Err(e));
                                    }
                                }
                            } else if !path.exists() {
                                let mut empty_playlist: Vec<TrackItem> = Vec::new();
                                match sort_playlist_tracks(&mut empty_playlist, &by) {
                                    Ok(()) => {
                                        save_playlist(&empty_playlist, &Some(path.clone()));
                                        println!(
                                            "[Playback] Created playlist '{}' at {} during sort",
                                            target_name,
                                            path.display()
                                        );
                                        let _ = resp.send(Ok(empty_playlist));
                                    }
                                    Err(e) => {
                                        let _ = resp.send(Err(e));
                                    }
                                }
                            } else {
                                match std::fs::read_to_string(&path) {
                                    Ok(content) => {
                                        match parse_playlist(content.as_bytes()) {
                                            Ok(mut target_pl) => {
                                                match sort_playlist_tracks(&mut target_pl, &by) {
                                                    Ok(()) => {
                                                        save_playlist(
                                                            &target_pl,
                                                            &Some(path.clone()),
                                                        );
                                                        let _ = resp.send(Ok(target_pl));
                                                    }
                                                    Err(e) => {
                                                        let _ = resp.send(Err(e));
                                                    }
                                                }
                                            }
                                            Err(e) => {
                                                let _ = resp.send(Err(format!(
                                                    "Invalid playlist file: {}",
                                                    e
                                                )));
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        let _ = resp
                                            .send(Err(format!("Failed to read playlist file: {}", e)));
                                    }
                                }
                            }
                        } else {
                            match reorder_active_playlist(&mut playlist, &mut playlist_idx, |tracks| sort_playlist_tracks(tracks, &by)) {
                                Ok(()) => {
                                    next_preload = None;
                                    save_playlist(&playlist, &current_playlist_path);
                                    persist_resume(&current_playlist_path, &playlist, playlist_idx);
                                    let _ = resp.send(Ok(playlist.clone()));
                                }
                                Err(e) => {
                                    let _ = resp.send(Err(e));
                                }
                            }
                        }
                    }
                    Some(Command::RemoveTrack { track_id, resp }) => {
                        let old_len = playlist.len();
                        let resume_index = playlist.iter().take(playlist_idx)
                            .filter(|track| track.track_id != track_id).count();
                        playlist.retain(|t| t.track_id != track_id);
                        let new_len = playlist.len();
                        if old_len == new_len {
                            let _ = resp.send(Err(format!("Track '{}' not found in playlist", track_id)));
                        } else {
                            playlist_idx = resume_index;
                            save_playlist(&playlist, &current_playlist_path);
                            persist_resume(&current_playlist_path, &playlist, playlist_idx);
                            next_preload = None; // Reset preload in case the deleted track was preloaded
                            println!("[Playback] Removed track '{}' from playlist", track_id);
                            let _ = resp.send(Ok(playlist.clone()));
                        }
                    }
                    Some(Command::PlayNowCustom { tracks, playlist_name, resp }) => {
                        let mut first = tracks[0].clone();
                        first.queue_idx = None;
                        let insert_pos = if let Some(name) = playlist_name {
                            println!("[CMD] PlayNowCustom on playlist '{name}'");
                            let target_path = get_playlist_path(&name, &default_playlist_path);
                            if current_playlist_path.as_ref() != Some(&target_path) {
                                save_playlist(&playlist, &current_playlist_path);
                                playlist = load_playlist_file(&target_path).unwrap_or_default();
                                current_playlist_path = Some(target_path);
                            }
                            let end = playlist.len();
                            insert_requested_tracks(&mut playlist, end, tracks)
                        } else {
                            println!("[CMD] PlayNowCustom on active playlist");
                            if current_playlist_path.is_none() {
                                current_playlist_path = Some(get_playlist_path("default", &default_playlist_path));
                            }
                            insert_requested_tracks(&mut playlist, playlist_idx, tracks)
                        };
                        playlist_idx = insert_pos + 1;
                        save_playlist(&playlist, &current_playlist_path);
                        persist_resume(&current_playlist_path, &playlist, playlist_idx);

                        player.stop();
                        let sid = SpotifyId::from_base62(&first.track_id).unwrap();
                        state
                            .playback_timeline
                            .mark_next_buffer_after_restart_as_track_start(first.track_id.clone());
                        playback_request.load(&player, SpotifyUri::Track { id: sid });
                        current = Some(first.clone());
                        next_preload = None;

                        let _ = resp.send(build_now_playing(
                            Some(&first),
                            "playing",
                            Some(0),
                            None,
                            state.active_listener_count(),
                            get_active_playlist_name(&current_playlist_path, &default_playlist_path),
                        ));
                    }
                    Some(Command::AddTracks { playlist_name, tracks, resp }) => {
                        println!("[CMD] AddTracks to playlist '{}'", playlist_name);
                        let target_path = get_playlist_path(&playlist_name, &default_playlist_path);
                        let mut target_playlist = Vec::new();
                        if target_path.exists() {
                            if let Ok(f) = File::open(&target_path) {
                                let reader = BufReader::new(f);
                                if let Ok(pl) = parse_playlist(reader) {
                                    target_playlist = pl;
                                }
                            }
                        }

                        let original_len = target_playlist.len();
                        let incoming_ids: std::collections::HashSet<String> = tracks.iter().map(|t| t.track_id.clone()).collect();
                        target_playlist.retain(|t| !incoming_ids.contains(&t.track_id));

                        for t in tracks {
                            let mut t_clone = t.clone();
                            t_clone.queue_idx = None;
                            target_playlist.push(t_clone);
                        }

                        let total_tracks = target_playlist.len();
                        save_playlist(&target_playlist, &Some(target_path.clone()));

                        let is_active = if let Some(ref curr_path) = current_playlist_path {
                            target_path == *curr_path
                        } else {
                            false
                        };
                        if is_active {
                            playlist_idx = playlist_index_after_edit(&playlist, &target_playlist, playlist_idx);
                            playlist = target_playlist;
                            persist_resume(&current_playlist_path, &playlist, playlist_idx);
                        }

                        let added_tracks = total_tracks.saturating_sub(original_len);

                        let _ = resp.send(Ok(PlaylistAddResult {
                            added_tracks,
                            total_tracks,
                        }));
                    }
                    Some(Command::DeleteWhere { playlist_name, tracks, albums, artists, playlist_tracks, resp }) => {
                        println!("[CMD] DeleteWhere in playlist '{}'", playlist_name);
                        let target_path = get_playlist_path(&playlist_name, &default_playlist_path);
                        let mut target_playlist = Vec::new();
                        if target_path.exists() {
                            if let Ok(f) = File::open(&target_path) {
                                let reader = BufReader::new(f);
                                if let Ok(pl) = parse_playlist(reader) {
                                    target_playlist = pl;
                                }
                            }
                        }

                        target_playlist.retain(|t| {
                            if tracks.contains(&t.track_id) {
                                return false;
                            }
                            if let Some(ref aid) = t.album_id {
                                if albums.contains(aid) {
                                    return false;
                                }
                            }
                            for artist_id in &t.artist_ids {
                                if artists.contains(artist_id) {
                                    return false;
                                }
                            }
                            if playlist_tracks.contains(&t.track_id) {
                                return false;
                            }
                            true
                        });

                        save_playlist(&target_playlist, &Some(target_path.clone()));

                        let is_active = if let Some(ref curr_path) = current_playlist_path {
                            target_path == *curr_path
                        } else {
                            false
                        };
                        if is_active {
                            playlist_idx = playlist_index_after_edit(&playlist, &target_playlist, playlist_idx);
                            playlist = target_playlist;
                            persist_resume(&current_playlist_path, &playlist, playlist_idx);
                            next_preload = None;
                        }

                        let _ = resp.send(Ok(()));
                    }
                    Some(Command::DeletePlaylist { playlist_name, resp }) => {
                        println!("[CMD] DeletePlaylist '{}'", playlist_name);
                        let target_path = get_playlist_path(&playlist_name, &default_playlist_path);
                        if target_path.exists() {
                            if let Err(e) = std::fs::remove_file(&target_path) {
                                let _ = resp.send(Err(format!("Failed to delete playlist file: {}", e)));
                                continue;
                            }
                        }

                        let is_active = if let Some(ref curr_path) = current_playlist_path {
                            target_path == *curr_path
                        } else {
                            false
                        };
                        if is_active {
                            current_playlist_path = default_playlist_path.clone();
                            playlist = Vec::new();
                            if let Some(gp) = &default_playlist_path {
                                if let Ok(f) = File::open(gp) {
                                    let reader = BufReader::new(f);
                                    if let Ok(pl) = parse_playlist(reader) {
                                        playlist = pl;
                                    }
                                }
                            }
                            playlist_idx = 0;
                            persist_resume(&current_playlist_path, &playlist, playlist_idx);
                            next_preload = None;
                        }

                        let _ = resp.send(Ok(()));
                    }
                    Some(Command::SkipCategory { category, resp }) => {
                        println!("[CMD] SkipCategory '{}'", category);
                        player.stop();

                        let mut final_item = None;
                        let old_queue_len = queue.len();
                        let old_playlist_idx = playlist_idx;
                        for _ in 0..old_queue_len + playlist.len() {
                            let Some(item) = take_next(&mut queue, &playlist, &mut playlist_idx) else {
                                break;
                            };
                            let is_same = current.as_ref().is_some_and(|cur| match category.as_str() {
                                "album" => item.album_id.is_some() && item.album_id == cur.album_id,
                                "artist" => item.artist_ids.iter().any(|id| cur.artist_ids.contains(id)),
                                _ => false,
                            });
                            if !is_same {
                                final_item = Some(item);
                                break;
                            }
                        }

                        if queue.len() != old_queue_len {
                            save_queue(&queue, &queue_path);
                        }
                        if playlist_idx != old_playlist_idx {
                            persist_resume(&current_playlist_path, &playlist, playlist_idx);
                        }

                        if let Some(item) = final_item {
                            let sid = SpotifyId::from_base62(&item.track_id).unwrap();
                            let uri = SpotifyUri::Track { id: sid };
                            println!("[Playback] Skipping category directly to '{}'", item.track_name);
                            current = Some(item.clone());
                            state
                                .playback_timeline
                                .mark_next_buffer_after_restart_as_track_start(
                                    item.track_id.clone(),
                                );
                            playback_request.load(&player, uri);
                            next_preload = None;

                            let _ = resp.send(build_now_playing(
                                Some(&item),
                                "playing",
                                Some(0),
                                None,
                                state.active_listener_count(),
                                get_active_playlist_name(
                                    &current_playlist_path,
                                    &default_playlist_path,
                                ),
                            ));
                        } else {
                            current = None;
                            *state.start_time.lock().unwrap() = None;
                            *state.position_ms.lock().unwrap() = None;
                            let _ = resp.send(build_now_playing(
                                None,
                                "idle",
                                None,
                                None,
                                state.active_listener_count(),
                                get_active_playlist_name(
                                    &current_playlist_path,
                                    &default_playlist_path,
                                ),
                            ));
                        }
                    }
                    None => {
                        println!("[Playback] Command channel closed. Exiting.");
                        break;
                    }
                }
            }
            ev = ev_rx.recv() => {
                if let Some(event) = ev {
                    let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");

                    match event {
                        PlayerEvent::PlayRequestIdChanged { play_request_id } => {
                            playback_request.acknowledge_load(play_request_id);
                        }
                        // **Capture duration when LibreSpot reports track metadata & Fetch Synced Lyrics**
                        PlayerEvent::TrackChanged { audio_item } => {
                            consecutive_unavailable_count = 0;
                            current_track_duration_ms = Some(audio_item.duration_ms);
                            let now = Instant::now();
                            position_ms_offset = 0;
                            start_instant = Some(now);
                            // Passthrough starts a new logical Ogg stream at granule zero for
                            // every track. GStreamer pipelines such as Opus keep one cumulative
                            // granule clock, so wait for their PCM marker instead of publishing
                            // a false zero-valued track origin during the transition.
                            track_start_samples = state.player_cfg.passthrough.then_some(0);
                            position_track_id = match &audio_item.track_id {
                                SpotifyUri::Track { id } => id.to_base62().ok(),
                                _ => current.as_ref().map(|track| track.track_id.clone()),
                            };
                            *state.start_time.lock().unwrap() = Some(now);
                            *state.position_ms.lock().unwrap() = Some(0);

                            if let Some(ref c) = current {
                                let np = build_now_playing(
                                    Some(c),
                                    "playing",
                                    Some(0),
                                    Some(audio_item.duration_ms),
                                    state.active_listener_count(),
                                    get_active_playlist_name(
                                        &current_playlist_path,
                                        &default_playlist_path,
                                    ),
                                );
                                let _ = state.tx_lyrics_ws.send(crate::models::WsMessage::NowPlaying(np));
                            }

                            if let Some(task) = lyrics_task.take() {
                                task.abort();
                            }
                            lyrics_generation += 1;
                            let generation = lyrics_generation;
                            let msg = crate::models::LyricsMessage::NoLyrics;
                            *state.current_lyrics.lock().unwrap() = Some(msg.clone());
                            let _ = state.tx_lyrics_ws.send(msg);

                            if let Some(track_id) = position_track_id.clone()
                                .filter(|id| current.as_ref().is_some_and(|track| track.track_id == *id))
                            {
                                let session = state.session.lock().unwrap().clone();
                                let client = lyrics_http.clone();
                                let cache_dir = lyrics_cache_dir.clone();
                                let tx = lyrics_tx.clone();
                                lyrics_task = Some(tokio::spawn(async move {
                                    let msg = crate::lyrics::fetch(&session, &client, &audio_item, &cache_dir).await;
                                    let _ = tx.send((generation, track_id, msg));
                                }));
                            }
                        }
                        PlayerEvent::EndOfTrack { play_request_id, ref track_id }
                        | PlayerEvent::Unavailable { play_request_id, ref track_id } => {
                            if current.is_none() || !playback_request.is_current(play_request_id, track_id) {
                                continue;
                            }

                            if let Some(task) = lyrics_task.take() {
                                task.abort();
                            }
                            lyrics_generation += 1;
                            println!("[{timestamp}] [PlayerEvent] Event: {event:?}");

                            if matches!(event, PlayerEvent::Unavailable { .. }) {
                                consecutive_unavailable_count += 1;
                                println!("[Playback] PlayerEvent::Unavailable received (consecutive count: {}). Attempting to recreate session and player...", consecutive_unavailable_count);

                                if consecutive_unavailable_count >= 3 {
                                    println!("[Playback] 🚨 Detected {} consecutive Unavailable tracks. Adding 2-second settle delay for transient network settling before retrying...", consecutive_unavailable_count);
                                    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
                                }

                                match recreate_session(&state).await {
                                    Ok(new_session) => {
                                        // Overwrite the session in state
                                        *state.session.lock().unwrap() = new_session.clone();
                                        state.spotify.catalog.set_session(new_session.clone());

                                        // Recreate the player and event channel
                                        let state_for_sink = state.clone();
                                        player = Player::new(
                                            state.player_cfg.clone(),
                                            new_session,
                                            Box::new(NoOpVolume),
                                            move || new_streaming_sink(&state_for_sink),
                                        );
                                        ev_rx = player.get_player_event_channel();
                                        playback_request = PlaybackRequest::default();
                                        println!("[Playback] Session and Player successfully recreated after PlayerEvent::Unavailable.");
                                    }
                                    Err(e) => {
                                        eprintln!("[Playback] ⚠️ Failed to recreate session and player during recovery: {}", e);
                                    }
                                }
                            } else {
                                // Reset count on a clean EndOfTrack
                                consecutive_unavailable_count = 0;
                            }

                            if let Some(item) = take_next(&mut queue, &playlist, &mut playlist_idx) {
                                let sid = SpotifyId::from_base62(&item.track_id).unwrap();
                                let uri = SpotifyUri::Track { id: sid };
                                if item.queue_idx.is_some() {
                                    save_queue(&queue, &queue_path);
                                } else {
                                    persist_resume(&current_playlist_path, &playlist, playlist_idx);
                                }
                                state
                                    .playback_timeline
                                    .mark_next_buffer_as_track_start(item.track_id.clone());
                                playback_request.load(&player, uri);
                                current = Some(item);
                                next_preload = None;
                            } else {
                                current = None;
                                *state.start_time.lock().unwrap() = None;
                                *state.position_ms.lock().unwrap() = None;
                                current_track_duration_ms = None;
                                position_ms_offset = 0;
                                start_instant = None;
                                track_start_samples = None;
                                position_track_id = None;
                                state.playback_timeline.clear();

                                // Broadcast Idle state
                                let msg = crate::models::LyricsMessage::Idle;
                                *state.current_lyrics.lock().unwrap() = Some(msg.clone());
                                let _ = state.tx_lyrics_ws.send(msg);

                                let np = build_now_playing(
                                    None,
                                    "idle",
                                    None,
                                    None,
                                    state.active_listener_count(),
                                    get_active_playlist_name(
                                        &current_playlist_path,
                                        &default_playlist_path,
                                    ),
                                );
                                let _ = state.tx_lyrics_ws.send(crate::models::WsMessage::NowPlaying(np));
                            }
                        }
                        PlayerEvent::PositionChanged { position_ms, track_id, .. } => {
                            let now = Instant::now();
                            *state.start_time.lock().unwrap() = Some(now);
                            *state.position_ms.lock().unwrap() = Some(position_ms);
                            position_ms_offset = position_ms;
                            start_instant = Some(now);
                            let current_total = *state.total_samples.lock().unwrap();
                            let offset_frames = (position_ms as u64 * 44100) / 1000;
                            track_start_samples = Some(current_total.saturating_sub(offset_frames));
                            position_track_id = match track_id {
                                SpotifyUri::Track { id } => id.to_base62().ok(),
                                _ => current.as_ref().map(|track| track.track_id.clone()),
                            };
                        }
                        _ => {
                            println!("[{timestamp}] [PlayerEvent] Event: {event:?}");
                        }
                    }
                }
            }
        }
    }
}

/// Creates a brand new, connected librespot session with the reusable playback credentials.
pub async fn recreate_session(
    state: &AppState,
) -> Result<librespot::core::session::Session, Box<dyn std::error::Error + Send + Sync>> {
    println!("[OAuth] Creating a fresh librespot session...");

    let cache_dir = crate::cache_paths::spotifm_cache_dir(state.cli.playlist_path.as_deref());

    let cache = librespot::core::cache::Cache::new(
        Some(cache_dir),
        None::<std::path::PathBuf>,
        None::<std::path::PathBuf>,
        None,
    )?;

    let credentials = cache.credentials().ok_or(
        "Reusable librespot playback credentials are missing; restart Spotifm to authorize playback",
    )?;
    let session = librespot::core::session::Session::new(
        librespot::core::config::SessionConfig::default(),
        Some(cache),
    );

    println!("[OAuth/Playback] Connecting a fresh session with reusable credentials...");
    librespot::core::session::Session::connect(&session, credentials, true).await?;
    println!("[OAuth] Fresh librespot session successfully connected.");

    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> TrackItem {
        TrackItem {
            track_id: id.to_string(),
            track_name: id.to_string(),
            artists: Vec::new(),
            queue_idx: None,
            artist_ids: Vec::new(),
            album_id: None,
            album_name: None,
            cover_url: None,
            playlist_id: None,
            playlist_name: None,
        }
    }

    #[test]
    fn queued_tracks_play_once_before_the_playlist_resumes() {
        let playlist = [track("first"), track("second"), track("third")];
        let mut queue = VecDeque::new();
        let mut cursor = 1;
        queue_tracks(
            &mut queue,
            vec![track("request"), track("third"), track("request")],
        );

        assert_eq!(
            peek_next(&queue, &playlist, cursor).unwrap().track_id,
            "request"
        );
        assert_eq!(queue.len(), 2);
        assert_eq!(
            take_next(&mut queue, &playlist, &mut cursor)
                .unwrap()
                .track_id,
            "request"
        );
        let queued_third = take_next(&mut queue, &playlist, &mut cursor).unwrap();
        assert_eq!(queued_third.track_id, "third");
        assert_eq!(cursor, 1);
        assert!(queue.is_empty());
        assert!(playlist.iter().all(|track| track.queue_idx.is_none()));

        let (_, previous) =
            select_previous_library(&playlist, Some(&queued_third), cursor, 1).unwrap();
        assert_eq!(previous.track_id, "first");
        assert_eq!(
            take_next(&mut queue, &playlist, &mut cursor)
                .unwrap()
                .track_id,
            "second"
        );
        assert_eq!(
            take_next(&mut queue, &playlist, &mut cursor)
                .unwrap()
                .track_id,
            "third"
        );
    }

    #[test]
    fn imports_legacy_queue_once_and_keeps_it_across_playlists() {
        let directory =
            std::env::temp_dir().join(format!("spotifm-queue-{}", rand::random::<u64>()));
        let default_path = directory.join("default.json");
        let named_path = directory.join("named.json");
        let queue_path = directory.join(".queue");
        let mut later = track("later");
        later.queue_idx = Some(5);
        let mut earlier = track("earlier");
        earlier.queue_idx = Some(2);
        let mut named = track("named");
        named.queue_idx = Some(0);
        save_playlist(&[later, earlier], &Some(default_path.clone()));
        save_playlist(&[named], &Some(named_path.clone()));

        let default_path = Some(default_path);
        let mut queue = load_queue(&queue_path, &default_path);
        let playlist = parse_playlist(File::open(named_path).unwrap()).unwrap();
        assert_eq!(playlist[0].queue_idx, None);
        let mut cursor = 0;
        assert_eq!(
            take_next(&mut queue, &playlist, &mut cursor)
                .unwrap()
                .track_id,
            "earlier"
        );
        save_queue(&queue, &queue_path);

        let mut queue = load_queue(&queue_path, &default_path);
        assert_eq!(
            take_next(&mut queue, &playlist, &mut cursor)
                .unwrap()
                .track_id,
            "later"
        );
        assert_eq!(
            take_next(&mut queue, &playlist, &mut cursor)
                .unwrap()
                .track_id,
            "named"
        );
        assert!(queue.is_empty());
        save_queue(&queue, &queue_path);
        assert!(load_queue(&queue_path, &default_path).is_empty());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn queued_tracks_resume_the_selected_playlist_after_restart() {
        let directory =
            std::env::temp_dir().join(format!("spotifm-resume-{}", rand::random::<u64>()));
        let default_path = Some(directory.join("default.json"));
        let afx_path = Some(directory.join("afx.json"));
        let resume_path = directory.join(".active-playlist");
        let queue_path = directory.join(".queue");
        save_playlist(&[track("default track")], &default_path);
        let afx_tracks = [track("afx first"), track("afx next")];
        save_playlist(&afx_tracks, &afx_path);

        let mut cursor = 1;
        save_playlist_resume(&resume_path, &afx_path, &default_path, &afx_tracks, cursor);
        let mut queue = VecDeque::new();
        queue_tracks(
            &mut queue,
            vec![track("first request"), track("second request")],
        );
        assert_eq!(
            take_next(&mut queue, &afx_tracks, &mut cursor)
                .unwrap()
                .track_id,
            "first request"
        );
        assert_eq!(cursor, 1);
        save_queue(&queue, &queue_path);

        let (path, playlist, mut cursor) = restore_playlist(&resume_path, &default_path);
        assert_eq!(path, afx_path);
        let mut queue = load_queue(&queue_path, &default_path);
        assert_eq!(
            take_next(&mut queue, &playlist, &mut cursor)
                .unwrap()
                .track_id,
            "second request"
        );
        assert_eq!(
            take_next(&mut queue, &playlist, &mut cursor)
                .unwrap()
                .track_id,
            "afx next"
        );
        assert!(load_playlist_file(default_path.as_deref().unwrap())
            .unwrap()
            .iter()
            .all(|track| track.track_id == "default track"));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn explicit_play_keeps_the_queue_and_the_next_playlist_track() {
        let mut playlist = vec![track("afx first"), track("afx next")];
        let mut queue = VecDeque::new();
        queue_tracks(&mut queue, vec![track("queued request")]);

        let insert_at = insert_requested_tracks(&mut playlist, 1, vec![track("play now")]);
        assert_eq!(playlist[insert_at].track_id, "play now");
        let mut cursor = insert_at + 1;
        assert_eq!(
            take_next(&mut queue, &playlist, &mut cursor)
                .unwrap()
                .track_id,
            "queued request"
        );
        assert_eq!(
            take_next(&mut queue, &playlist, &mut cursor)
                .unwrap()
                .track_id,
            "afx next"
        );
    }

    #[test]
    fn playlist_edits_preserve_the_next_surviving_track() {
        let old = [track("first"), track("deleted"), track("next")];
        let mut new = [track("first"), track("next")];
        let mut cursor = playlist_index_after_edit(&old, &new, 1);
        assert_eq!(new[cursor].track_id, "next");
        reorder_active_playlist(&mut new, &mut cursor, |tracks| tracks.reverse());
        assert_eq!(new[cursor].track_id, "next");
    }

    #[test]
    fn stale_requests_and_failed_preloads_do_not_advance_playback() {
        let playing = SpotifyUri::Track {
            id: SpotifyId { id: 1 },
        };
        let preloading = SpotifyUri::Track {
            id: SpotifyId { id: 2 },
        };
        let mut request = PlaybackRequest {
            track: Some(playing.clone()),
            pending_loads: 2,
            id: Some(10),
        };

        assert!(!request.is_current(10, &playing));
        request.acknowledge_load(11);
        assert!(!request.is_current(11, &playing));
        request.acknowledge_load(12);
        assert!(!request.is_current(11, &playing));
        assert!(!request.is_current(12, &preloading));
        assert!(request.is_current(12, &playing));
    }
}
