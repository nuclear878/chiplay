
use eframe::egui;
use rodio::{Decoder, DeviceSinkBuilder, Player};
use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(target_os = "windows")]
const YT_DLP_BYTES: &[u8] = include_bytes!("../bin/yt-dlp.exe");
#[cfg(target_os = "windows")]
const YT_DLP_FILENAME: &str = "chiplay_yt-dlp.exe";

#[cfg(not(target_os = "windows"))]
const YT_DLP_BYTES: &[u8] = include_bytes!("../bin/yt-dlp");
#[cfg(not(target_os = "windows"))]
const YT_DLP_FILENAME: &str = "chiplay_yt-dlp";

fn get_embedded_yt_dlp() -> Result<PathBuf, String> {
    let temp_path = env::temp_dir().join(YT_DLP_FILENAME);

    let needs_write = match fs::metadata(&temp_path) {
        Ok(meta) => meta.len() != YT_DLP_BYTES.len() as u64,
        Err(_) => true,
    };

    if needs_write {
        fs::write(&temp_path, YT_DLP_BYTES)
            .map_err(|e| format!("Не удалось распаковать встроенный yt-dlp: {}", e))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&temp_path)
                .map_err(|e| format!("Ошибка чтения прав файла: {}", e))?
                .permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&temp_path, perms)
                .map_err(|e| format!("Не удалось выдать права на запуск yt-dlp: {}", e))?;
        }
    }

    Ok(temp_path)
}

struct ActiveStream {
    child: Child,
    temp_file: PathBuf,
}

impl Drop for ActiveStream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.temp_file);
    }
}

#[derive(Clone)]
struct TrackItem {
    id: String,
    title: String,
    url: String,
    duration_secs: f64,
}

fn fetch_playlist_batch(
    yt_dlp_path: &PathBuf,
    source_url: &str,
    start_idx: usize,
    count: usize,
) -> Result<Vec<TrackItem>, String> {
    let end_idx = start_idx + count - 1;
    let range = format!("{}-{}", start_idx, end_idx);

    let output = Command::new(yt_dlp_path)
        .args([
            "--flat-playlist",
            "--playlist-items",
            &range,
            "--print",
            "%(id)s\t%(title)s\t%(duration)s\t%(webpage_url)s",
            source_url,
        ])
        .output()
        .map_err(|e| format!("Ошибка запуска yt-dlp: {}", e))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let msg = err.lines().last().unwrap_or("Неизвестная ошибка");
        return Err(format!("yt-dlp: {}", msg));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut items = Vec::new();

    for line in stdout.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 2 {
            let id = parts[0].trim().to_string();
            let title = parts[1].trim().to_string();
            let duration_secs = parts
                .get(2)
                .unwrap_or(&"0")
                .trim()
                .parse::<f64>()
                .unwrap_or(0.0);

            let raw_url = parts.get(3).unwrap_or(&"").trim();
            let video_url = if raw_url.starts_with("http") {
                raw_url.to_string()
            } else {
                format!("{}{}{}", "https://youtube.com", "/watch?v=", id)
            };

            if !id.is_empty() && id != "NA" {
                items.push(TrackItem {
                    url: video_url,
                    id,
                    title,
                    duration_secs,
                });
            }
        }
    }

    Ok(items)
}

enum AudioCommand {
    LoadUrl(String),
    Pause,
    Resume,
    Stop,
    Next,
    Prev,
    Seek(f64),
    SetVolume(f32),
}

struct PlayerState {
    status: String,
    track_title: String,
    track_index: usize,
    total_loaded: usize,
    has_more: bool,
    position_secs: f64,
    duration_secs: f64,
}
fn start_track_playback(
    yt_dlp_path: &PathBuf,
    track: &TrackItem,
    play_seq: u64,
    sink_mixer: &rodio::mixer::Mixer,
    player: &mut Player,
    active_stream: &mut Option<ActiveStream>,
) -> Result<(), String> {
    player.stop();
    *active_stream = None;
    *player = Player::connect_new(sink_mixer);

    // Абсолютно уникальное имя файла для каждого запуска (исключает любые конфликты при Prev/Next)
    let temp_audio = env::temp_dir().join(format!("chiplay_{}_{}.tmp", track.id, play_seq));
    let _ = fs::remove_file(&temp_audio);

    let mut child = Command::new(yt_dlp_path)
        .args([
            "-f",
            "bestaudio[ext=m4a]/bestaudio",
            "--no-playlist",
            "-o",
            "-",
            &track.url,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Ошибка запуска yt-dlp: {}", e))?;

    let mut stdout = child.stdout.take().ok_or("Не удалось перехватить stdout")?;
    let mut writer =
        File::create(&temp_audio).map_err(|e| format!("Ошибка создания буфера: {}", e))?;

    thread::spawn(move || {
        let _ = io::copy(&mut stdout, &mut writer);
    });

    let start_wait = Instant::now();
    let mut ready = false;
    while start_wait.elapsed() < Duration::from_secs(15) {
        if let Ok(meta) = fs::metadata(&temp_audio) {
            if meta.len() >= 65_536 {
                ready = true;
                break;
            }
        }
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        thread::sleep(Duration::from_millis(150));
    }

    if ready {
        *active_stream = Some(ActiveStream {
            child,
            temp_file: temp_audio.clone(),
        });
        let reader_file =
            File::open(&temp_audio).map_err(|e| format!("Ошибка чтения буфера: {}", e))?;
        let reader = BufReader::new(reader_file);
        let source = Decoder::new(reader).map_err(|e| format!("Ошибка декодера: {}", e))?;

        player.append(source);
        player.play();
        Ok(())
    } else {
        let mut err_msg = String::new();
        if let Some(mut stderr) = child.stderr.take() {
            let _ = stderr.read_to_string(&mut err_msg);
        }
        let _ = child.kill();
        let _ = fs::remove_file(&temp_audio);
        let first_line = err_msg.lines().last().unwrap_or("Таймаут буферизации");
        Err(format!("yt-dlp: {}", first_line))
    }
}
fn spawn_audio_thread() -> (Sender<AudioCommand>, Receiver<PlayerState>) {
    let (cmd_tx, cmd_rx) = mpsc::channel::<AudioCommand>();
    let (state_tx, state_rx) = mpsc::channel::<PlayerState>();
    let mut current_volume: f32 = 1.0;


    thread::spawn(move || {
        let sink = DeviceSinkBuilder::open_default_sink()
            .expect("Не удалось открыть аудиоустройство");
        let mut player = Player::connect_new(sink.mixer());

        let mut current_status = String::from("Ожидание ссылки");
        let mut last_ui_update = Instant::now();
        let mut active_stream: Option<ActiveStream> = None;
        let mut play_seq: u64 = 0;

        let mut source_url = String::new();
        let mut queue: Vec<TrackItem> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        let mut current_idx: usize = 0;
        let mut next_fetch_pos: usize = 1;
        let mut has_more = false;
        let mut is_playing_queue = false;
        let mut track_has_started = false;
        let mut is_fetching_more = false;

        let (batch_tx, batch_rx) = mpsc::channel::<Result<Vec<TrackItem>, String>>();
        const BATCH_SIZE: usize = 15;

        let notify_status = |status: &str, queue: &[TrackItem], idx: usize, more: bool| {
            let (title, dur) = queue
                .get(idx)
                .map(|t| (t.title.clone(), t.duration_secs))
                .unwrap_or_else(|| ("Нет активного трека".into(), 0.0));

            let _ = state_tx.send(PlayerState {
                status: status.to_string(),
                track_title: title,
                track_index: if queue.is_empty() { 0 } else { idx + 1 },
                total_loaded: queue.len(),
                has_more: more,
                position_secs: 0.0,
                duration_secs: dur,
            });
        };

        loop {
            if let Ok(batch_res) = batch_rx.try_recv() {
                is_fetching_more = false;
                if let Ok(new_items) = batch_res {
                    if new_items.is_empty() {
                        has_more = false;
                    } else {
                        next_fetch_pos += new_items.len();
                        for item in new_items {
                            if seen_ids.insert(item.id.clone()) {
                                queue.push(item);
                            }
                        }
                    }
                }
            }

            match cmd_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(cmd) => match cmd {
                                        AudioCommand::SetVolume(vol) => {
                        current_volume = vol;
                        player.set_volume(current_volume);
                    }

                    AudioCommand::LoadUrl(url) => {
                        player.stop();
                        active_stream = None;
                        queue.clear();
                        seen_ids.clear();
                        current_idx = 0;
                        next_fetch_pos = 1;
                        has_more = false;
                        is_playing_queue = false;
                        track_has_started = false;
                        source_url = url.clone();

                        notify_status("Загрузка списка треков...", &queue, current_idx, has_more);

                        match get_embedded_yt_dlp() {
                            Ok(yt_dlp_path) => {
                                match fetch_playlist_batch(&yt_dlp_path, &source_url, 1, BATCH_SIZE)
                                {
                                    Ok(items) if !items.is_empty() => {
                                        next_fetch_pos = 1 + items.len();
                                        has_more = items.len() == BATCH_SIZE;
                                        for item in items {
                                            if seen_ids.insert(item.id.clone()) {
                                                queue.push(item);
                                            }
                                        }

                                        notify_status(
                                            "Буферизация первого трека...",
                                            &queue,
                                            0,
                                            has_more,
                                        );
                                        play_seq += 1;
                                        match start_track_playback(
                                            &yt_dlp_path,
                                            &queue[0],
                                            play_seq,
                                            sink.mixer(),
                                            &mut player,
                                            &mut active_stream,
                                        ) {
                                            Ok(()) => {
                                                player.set_volume(current_volume);
                                                is_playing_queue = true;
                                                track_has_started = false;
                                                current_status = "Воспроизведение".into();
                                            }
                                            Err(e) => current_status = e,
                                        }
                                    }
                                    Ok(_) => {
                                        current_status = "Треки не найдены по этой ссылке".into();
                                    }
                                    Err(e) => current_status = e,
                                }
                            }
                            Err(e) => current_status = e,
                        }
                    }
                    AudioCommand::Next => {
                        if current_idx + 1 < queue.len() {
                            current_idx += 1;
                            track_has_started = false;
                            if let Ok(yt_dlp_path) = get_embedded_yt_dlp() {
                                notify_status(
                                    "Загрузка следующего трека...",
                                    &queue,
                                    current_idx,
                                    has_more,
                                );
                                play_seq += 1;
                                match start_track_playback(
                                    &yt_dlp_path,
                                    &queue[current_idx],
                                    play_seq,
                                    sink.mixer(),
                                    &mut player,
                                    &mut active_stream,
                                ) {
                                    Ok(()) => {
                                        is_playing_queue = true;
                                        current_status = "Воспроизведение".into();
                                    }
                                    Err(e) => current_status = e,
                                }
                            }
                        }
                    }
                    AudioCommand::Prev => {
                        if current_idx > 0 {
                            current_idx -= 1;
                            track_has_started = false;
                            if let Ok(yt_dlp_path) = get_embedded_yt_dlp() {
                                notify_status(
                                    "Загрузка предыдущего трека...",
                                    &queue,
                                    current_idx,
                                    has_more,
                                );
                                play_seq += 1;
                                match start_track_playback(
                                    &yt_dlp_path,
                                    &queue[current_idx],
                                    play_seq,
                                    sink.mixer(),
                                    &mut player,
                                    &mut active_stream,
                                ) {
                                    Ok(()) => {
                                        is_playing_queue = true;
                                        current_status = "Воспроизведение".into();
                                    }
                                    Err(e) => current_status = e,
                                }
                            }
                        }
                    }
                    AudioCommand::Pause => {
                        player.pause();
                        is_playing_queue = false;
                        current_status = "Пауза".into();
                    }
                    AudioCommand::Resume => {
                        player.play();
                        is_playing_queue = true;
                        current_status = "Воспроизведение".into();
                    }
                    AudioCommand::Stop => {
                        player.stop();
                        active_stream = None;
                        is_playing_queue = false;
                        track_has_started = false;
                        current_status = "Остановлено".into();
                    }
                    AudioCommand::Seek(secs) => {
                        if let Err(e) = player.try_seek(Duration::from_secs_f64(secs)) {
                            current_status = format!("Перемотка недоступна: {:?}", e);
                        }
                    }
                },
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }

            if !player.empty() && player.get_pos() > Duration::from_millis(200) {
                track_has_started = true;
            }

            if has_more && !is_fetching_more && queue.len().saturating_sub(current_idx) <= 3 {
                if let Ok(yt_dlp_path) = get_embedded_yt_dlp() {
                    is_fetching_more = true;
                    let tx = batch_tx.clone();
                    let url_clone = source_url.clone();
                    let start = next_fetch_pos;
                    thread::spawn(move || {
                        let res = fetch_playlist_batch(&yt_dlp_path, &url_clone, start, BATCH_SIZE);
                        let _ = tx.send(res);
                    });
                }
            }

            if is_playing_queue && track_has_started && player.empty() {
                track_has_started = false;
                if current_idx + 1 < queue.len() {
                    current_idx += 1;
                    if let Ok(yt_dlp_path) = get_embedded_yt_dlp() {
                        notify_status(
                            "Переход к следующему треку...",
                            &queue,
                            current_idx,
                            has_more,
                        );
                        play_seq += 1;
                        match start_track_playback(
                            &yt_dlp_path,
                            &queue[current_idx],
                            play_seq,
                            sink.mixer(),
                            &mut player,
                            &mut active_stream,
                        ) {
                            Ok(()) => current_status = "Воспроизведение".into(),
                            Err(e) => {
                                current_status = e;
                                is_playing_queue = false;
                            }
                        }
                    }
                } else if !has_more {
                    is_playing_queue = false;
                    current_status = "Плейлист завершен".into();
                }
            }

            if last_ui_update.elapsed() >= Duration::from_millis(150) {
                let (title, dur) = queue
                    .get(current_idx)
                    .map(|t| (t.title.clone(), t.duration_secs))
                    .unwrap_or_else(|| ("Нет активного трека".into(), 0.0));

                let pos = if player.empty() {
                    0.0
                } else {
                    player.get_pos().as_secs_f64()
                };

                let _ = state_tx.send(PlayerState {
                    status: current_status.clone(),
                    track_title: title,
                    track_index: if queue.is_empty() { 0 } else { current_idx + 1 },
                    total_loaded: queue.len(),
                    has_more,
                    position_secs: pos,
                    duration_secs: dur,
                });
                last_ui_update = Instant::now();
            }
        }
    });

    (cmd_tx, state_rx)
}

                   
            struct StreamPlayerApp {
    url_input: String,
    state: PlayerState,
    slider_pos: f64,
    is_dragging_slider: bool,
    volume: f32,
    cmd_tx: Sender<AudioCommand>,
    state_rx: Receiver<PlayerState>,
}

impl eframe::App for StreamPlayerApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        while let Ok(new_state) = self.state_rx.try_recv() {
            self.state = new_state;
        }
                    ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.label("🔊 Громкость:");
                let vol_slider = egui::Slider::new(&mut self.volume, 0.0..=1.0).show_value(false);

                if ui.add_sized([140.0, 20.0], vol_slider).changed() {
                    let _ = self.cmd_tx.send(AudioCommand::SetVolume(self.volume));
                }

                ui.label(format!("{}%", (self.volume * 100.0).round() as u32));
            });

           
        egui::CentralPanel::default().show(ui, |ui| {
            ui.heading("Rust Stream Player");
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.label("URL:");
                ui.add(
                    egui::TextEdit::singleline(&mut self.url_input)
                        .hint_text("Ссылка на трек, плейлист или Джем...")
                        .desired_width(360.0),
                );
            });

            ui.add_space(8.0);

            if self.state.total_loaded > 0 {
                let plus = if self.state.has_more { "+" } else { "" };
                ui.label(
                    egui::RichText::new(format!(
                        "[{}/{}{}] {}",
                        self.state.track_index,
                        self.state.total_loaded,
                        plus,
                        self.state.track_title
                    ))
                    .strong(),
                );
                ui.add_space(6.0);
            }

            ui.horizontal(|ui| {
                if ui.button("▶ Загрузить").clicked() && !self.url_input.trim().is_empty() {
                    let _ = self
                        .cmd_tx
                        .send(AudioCommand::LoadUrl(self.url_input.trim().to_string()));
                }
                if ui.button("⏮ Пред.").clicked() {
                    let _ = self.cmd_tx.send(AudioCommand::Prev);
                }
                if ui.button("⏭ След.").clicked() {
                    let _ = self.cmd_tx.send(AudioCommand::Next);
                }
                if ui.button("⏸ Пауза").clicked() {
                    let _ = self.cmd_tx.send(AudioCommand::Pause);
                }
                if ui.button("⏯ Продолж.").clicked() {
                    let _ = self.cmd_tx.send(AudioCommand::Resume);
                }
                if ui.button("⏹ Стоп").clicked() {
                    let _ = self.cmd_tx.send(AudioCommand::Stop);
                }
            });

            ui.add_space(12.0);

            if self.state.duration_secs > 0.0 {
                ui.horizontal(|ui| {
                    if !self.is_dragging_slider {
                        self.slider_pos = self.state.position_secs;
                    }

                    let slider = egui::Slider::new(
                        &mut self.slider_pos,
                        0.0..=self.state.duration_secs,
                    )
                    .show_value(false);

                    let response = ui.add(slider);

                    if response.drag_started() {
                        self.is_dragging_slider = true;
                    }

                    if response.drag_stopped() {
                        self.is_dragging_slider = false;
                        let _ = self.cmd_tx.send(AudioCommand::Seek(self.slider_pos));
                    }

                    let cur = self.slider_pos as u64;
                    let tot = self.state.duration_secs as u64;
                    ui.label(format!(
                        "{:02}:{:02} / {:02}:{:02}",
                        cur / 60,
                        cur % 60,
                        tot / 60,
                        tot % 60
                    ));
                });
                ui.add_space(8.0);
            }

            ui.separator();
            ui.label(format!("Статус: {}", self.state.status));
        });

        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
}

fn main() -> eframe::Result {
    let (cmd_tx, state_rx) = spawn_audio_thread();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([480.0, 250.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Rust Stream Player",
        options,
        Box::new(|_cc| {
            Ok(Box::new(StreamPlayerApp {
                url_input: String::new(),
                state: PlayerState {
                    status: "Готов к работе".into(),
                    track_title: String::new(),
                    track_index: 0,
                    total_loaded: 0,
                    has_more: false,
                    position_secs: 0.0,
                    duration_secs: 0.0,
                },
                slider_pos: 0.0,
                is_dragging_slider: false,
                volume: 1.0,
                cmd_tx,
                state_rx,
            }))
        }),
    )
}
