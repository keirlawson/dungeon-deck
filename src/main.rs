use ab_glyph::FontRef;
use ab_glyph::PxScale;
use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use clap::Parser;
use env_logger::Env;
use image::DynamicImage;
use image::ImageBuffer;
use image::ImageReader;
use image::Rgb;
use image::imageops;
use image::imageops::FilterType;
use log::debug;
use log::error;
use log::info;
use log::warn;
use mqtt::Client;
use paho_mqtt as mqtt;
use rodio::Decoder;
use rodio::DeviceSinkBuilder;
use rodio::Player;
use rodio::Source;
use rodio::source;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::{fs::File, io::BufReader};
use streamdeck::{Error, StreamDeck, pids};

const PLAY_IMG: &[u8] = include_bytes!("../img/play.png");
const STOP_IMG: &[u8] = include_bytes!("../img/stop.png");
const DEFAULT_CONFIG_LOCATION: &str = "./dungeon.toml";

const FONT_DATA: &[u8] = include_bytes!("../unifont.otf");
const BLACK: Rgb<u8> = Rgb([0, 0, 0]);
const WHITE: Rgb<u8> = Rgb([255, 255, 255]);
const DEFAULT_TEXT_HEIGHT: f32 = 15.0;
const DEFAULT_BRIGHTNESS: u8 = 100;

struct Button {
    config: ButtonConfig,
    playing: bool,
    image: Option<DynamicImage>,
    playlist_contents: Option<Vec<PathBuf>>,
}

impl Default for Button {
    fn default() -> Self {
        Button {
            config: ButtonConfig {
                text: None,
                text_size: None,
                image: None,
                sound: None,
                repeat: false,
                topic: None,
                payload: None,
                playlist: None,
            },
            playing: false,
            image: None,
            playlist_contents: None,
        }
    }
}

#[derive(Deserialize)]
struct BrokerConfig {
    host: String,
    user: String,
    pass: String,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "kebab-case")]
struct ButtonConfig {
    text: Option<String>,
    text_size: Option<f32>,
    image: Option<PathBuf>,
    sound: Option<PathBuf>,
    #[serde(default)]
    repeat: bool,
    topic: Option<String>,
    payload: Option<String>,
    playlist: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Row {
    one: Option<ButtonConfig>,
    two: Option<ButtonConfig>,
    three: Option<ButtonConfig>,
    four: Option<ButtonConfig>,
    five: Option<ButtonConfig>,
    six: Option<ButtonConfig>,
    seven: Option<ButtonConfig>,
    eight: Option<ButtonConfig>,
}

impl Row {
    fn list(self, limit: usize) -> Vec<Option<ButtonConfig>> {
        [
            self.one, self.two, self.three, self.four, self.five, self.six, self.seven, self.eight,
        ]
        .into_iter()
        .take(limit)
        .collect()
    }
}

#[derive(Deserialize)]
struct Buttons {
    first: Option<Row>,
    second: Option<Row>,
    third: Option<Row>,
    fourth: Option<Row>,
}

impl Buttons {
    fn list(self, device: Device) -> Vec<Option<ButtonConfig>> {
        let it = [self.first, self.second, self.third, self.fourth].into_iter();
        let it = it.take(device.rows());
        it.flat_map(|row| match row {
            Some(r) => r.list(device.columns()),
            None => std::iter::repeat_n(None, device.columns()).collect(),
        })
        .collect()
    }
}

#[derive(Deserialize)]
enum Device {
    Original,
    OriginalV2,
    Mk2,
    Mini,
    RevisedMini,
    XL,
}

impl Device {
    fn rows(&self) -> usize {
        match self {
            Device::Mk2 | Device::Original | Device::OriginalV2 => 3,
            Device::RevisedMini | Device::Mini => 2,
            Device::XL => 4,
        }
    }

    fn columns(&self) -> usize {
        match self {
            Device::Mk2 | Device::Original | Device::OriginalV2 => 5,
            Device::RevisedMini | Device::Mini => 3,
            Device::XL => 8,
        }
    }
}

#[derive(Deserialize)]
struct Config {
    device: Device,
    brightness: Option<u8>,
    mqtt: Option<BrokerConfig>,
    buttons: Buttons,
    #[serde(default)]
    playicon: bool,
}

fn connect_mqtt(config: BrokerConfig) -> Result<Client> {
    let broker_url = format!("mqtt://{}", config.host);

    let con_opts = mqtt::ConnectOptionsBuilder::new()
        .user_name(config.user)
        .password(config.pass)
        .automatic_reconnect(Duration::from_secs(1), Duration::from_secs(15))
        .finalize();

    let client = mqtt::Client::new(broker_url.as_str())?;

    client.connect(Some(con_opts))?;

    info!("Connected to MQTT broker at {}", broker_url);

    Ok(client)
}

fn display_buttons(
    state: &HashMap<usize, Button>,
    deck: &mut StreamDeck,
    play_img: &DynamicImage,
    show_play_icon: bool,
) -> Result<()> {
    //FIXME still render initial play button when image not set
    state.iter().try_for_each(|(index, button)| {
        if let Some(img) = &button.image {
            let mut img = img.clone();
            if button.config.sound.is_some() && show_play_icon {
                imageops::overlay(&mut img, play_img, 0, 0);
            }
            write_image(index, deck, img)?;
        }

        Ok(())
    })
}

fn write_image(
    idx: &usize,
    deck: &mut StreamDeck,
    img: DynamicImage,
) -> std::result::Result<(), anyhow::Error> {
    let button_idx = *idx as u8;
    debug!("Writing image to button {}", button_idx);
    deck.set_button_image(button_idx, img).map_err(|e| e.into())
}

fn overlay_image(img: &DynamicImage, overlay_img: &DynamicImage) -> DynamicImage {
    let mut img = img.clone();
    imageops::overlay(&mut img, overlay_img, 0, 0);
    img
}

#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Args {
    config: Option<String>,
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(Env::default().default_filter_or("info")).init();
    let kill = Arc::new(AtomicBool::new(false));
    let k2 = kill.clone();
    ctrlc::set_handler(move || k2.store(true, Ordering::Relaxed)).unwrap();

    let args = Args::parse();
    let config_contents = if let Some(location) = args.config {
        fs::read_to_string(location)?
    } else {
        fs::read_to_string(DEFAULT_CONFIG_LOCATION)?
    };

    let config: Config = toml::from_str(&config_contents)?;

    let font = FontRef::try_from_slice(FONT_DATA)?;

    let broker_client = config.mqtt.map(connect_mqtt).transpose()?;

    const ELGATO_VID: u16 = 0x0fd9;
    let pid = match config.device {
        Device::Mk2 => pids::MK2,
        Device::RevisedMini => pids::REVISED_MINI,
        Device::Original => pids::ORIGINAL,
        Device::OriginalV2 => pids::ORIGINAL_V2,
        Device::Mini => pids::MINI,
        Device::XL => pids::XL,
    };
    let mut deck = StreamDeck::connect(ELGATO_VID, pid, None)?;
    info!("Connected to Stream Deck");

    let (width, height) = deck.kind().image_size();
    let play_img = image::load_from_memory(PLAY_IMG)?;
    let stop_img = image::load_from_memory(STOP_IMG)?;
    let buttons = config.buttons.list(config.device);
    let mut button_state = build_state(buttons, width, height, font)?;
    let brightness = config.brightness.unwrap_or(DEFAULT_BRIGHTNESS);
    deck.set_brightness(brightness)?;
    display_buttons(&button_state, &mut deck, &play_img, config.playicon)?;

    let stream = DeviceSinkBuilder::open_default_sink()?;
    let sink = Player::connect_new(stream.mixer());
    info!("Acquired audio sink");

    const POLL_WAIT: Duration = Duration::from_millis(250);
    loop {
        let result = deck.read_buttons(Some(POLL_WAIT));
        match result {
            Ok(pressed) => handle_press(
                &sink,
                &mut button_state,
                &pressed,
                &broker_client,
                &play_img,
                &stop_img,
                config.playicon,
                |idx, img| write_image(&idx, &mut deck, img),
            )
            .unwrap_or_else(|e| warn!("Error handling button press: {}", e)),
            Err(err) => {
                if !matches!(err, Error::NoData) {
                    bail!(err)
                }
            }
        }
        if kill.load(Ordering::Relaxed) {
            if let Some(cli) = broker_client {
                cli.disconnect(None).unwrap();
            }
            sink.stop();
            debug!("Exiting gracefully");
            break Ok(());
        }
    }
}

fn load_playlist(playlist: PathBuf) -> Result<Vec<PathBuf>> {
    let mut reader = m3u::Reader::open(&playlist)
        .with_context(|| format!("Unable to open playlist file at {}", playlist.display()))?;
    let contents: Result<Vec<_>> = reader
        .entries()
        .map(|entry| entry.map_err(|e| e.into()))
        .collect();
    let contents = contents.with_context(|| {
        format!(
            "Unable to read entries from playlist, is {} definitely a m3u file?",
            playlist.display()
        )
    })?;
    contents
        .into_iter()
        .map(|e| match e {
            m3u::Entry::Path(p) => playlist.parent().map(|a| a.join(p)).ok_or(anyhow!(
                "Playlist has no parent directory for files to be relative to"
            )),
            m3u::Entry::Url(_) => Err(anyhow!("Urls not supported in playlists")),
        })
        .collect()
}

fn build_state(
    buttons: Vec<Option<ButtonConfig>>,
    width: usize,
    height: usize,
    font: FontRef,
) -> Result<HashMap<usize, Button>> {
    buttons
        .into_iter()
        .map(move |conf| {
            let button = if let Some(conf) = conf {
                let image = prepare_image(&conf, width, height, &font)?;
                let playlist_contents = conf.playlist.clone().map(load_playlist).transpose()?;

                Button {
                    config: conf,
                    playing: false,
                    image,
                    playlist_contents,
                }
            } else {
                Button::default()
            };
            Ok(button)
        })
        .enumerate()
        .map(|(i, r)| r.map(|c| (i, c)))
        .collect::<Result<HashMap<usize, Button>>>()
}

fn prepare_image(
    conf: &ButtonConfig,
    width: usize,
    height: usize,
    font: &FontRef,
) -> Result<Option<DynamicImage>, anyhow::Error> {
    if let Some(text) = &conf.text {
        let mut image = ImageBuffer::from_pixel(width as u32, height as u32, BLACK);
        let line_height = 1.1;
        let size = conf.text_size.unwrap_or(DEFAULT_TEXT_HEIGHT);
        let scale = PxScale { x: size, y: size };
        let mut y = 0;
        text.split('\n').for_each(|txt| {
            imageproc::drawing::draw_text_mut(&mut image, WHITE, 0, y, scale, &font, txt);
            y += (scale.y * line_height).round() as i32;
        });
        Ok(Some(DynamicImage::ImageRgb8(image)))
    } else if let Some(path) = &conf.image {
        let image = ImageReader::open(path)
            .with_context(|| format!("Unable to open path {}", path.display()))?
            .decode()?;
        let image = image.resize(width as u32, height as u32, FilterType::Gaussian);
        Ok(Some(image))
    } else {
        Ok(None)
    }
}

fn pressed_idx(states: &[u8]) -> Option<usize> {
    states
        .iter()
        .enumerate()
        .find(|(_, state)| state == &&1)
        .map(|(i, _)| i)
}

#[allow(clippy::too_many_arguments)]
fn handle_press(
    player: &Player,
    buttons: &mut HashMap<usize, Button>,
    pressed: &[u8],
    mqtt: &Option<Client>,
    play_img: &DynamicImage,
    stop_img: &DynamicImage,
    show_play_icon: bool,
    mut render: impl FnMut(usize, DynamicImage) -> Result<()>,
) -> Result<()> {
    if let Some(idx) = pressed_idx(pressed) {
        debug!("Button {} pressed", idx);
        let button = buttons.get(&idx).unwrap();
        if button.playing {
            stop_playing(player, buttons, play_img, show_play_icon, &mut render)?;
        } else if let Some(playlist) = &button.playlist_contents {
            let files: Result<Vec<_>> = playlist.iter().map(decode_file).collect();
            let all = source::from_iter(files?);
            let repeat = button.config.repeat;
            stop_playing(player, buttons, play_img, show_play_icon, &mut render)?;
            if repeat {
                player.append(all.repeat_infinite());
            } else {
                player.append(all);
            }
            set_playing(buttons.get_mut(&idx).unwrap(), idx, stop_img, &mut render)?;
        } else if let Some(path) = &button.config.sound {
            let source = decode_file(path)?;
            debug!("Playing audio file {:?}", path);
            let repeat = button.config.repeat;
            stop_playing(player, buttons, play_img, show_play_icon, &mut render)?;
            if repeat {
                player.append(source.repeat_infinite());
            } else {
                player.append(source);
            }
            set_playing(buttons.get_mut(&idx).unwrap(), idx, stop_img, &mut render)?;
        }

        let button = buttons.get(&idx).unwrap();
        if let (Some(mqtt), Some(topic), Some(payload)) =
            (mqtt, &button.config.topic, &button.config.payload)
        {
            let message = mqtt::Message::new(topic, payload.as_str(), mqtt::QOS_0);
            debug!(
                "Sending message to topic {} with payload {}",
                topic, payload
            );
            if let Err(err) = mqtt.publish(message) {
                error!(
                    "Unable to send message with payload of {} to topic {}: {}",
                    payload, topic, err
                );
            };
        }
    } else {
        debug!("Buttons released");
    }
    Ok(())
}

// The player is shared by every audio button. Stopping it must also reset
// the button that owned the previous sound, even when another button was pressed.
fn stop_playing(
    player: &Player,
    buttons: &mut HashMap<usize, Button>,
    play_img: &DynamicImage,
    show_play_icon: bool,
    render: &mut impl FnMut(usize, DynamicImage) -> Result<()>,
) -> Result<()> {
    player.stop();
    for (&idx, button) in buttons.iter_mut().filter(|(_, button)| button.playing) {
        button.playing = false;
        let image = match &button.image {
            Some(img) if show_play_icon => overlay_image(img, play_img),
            Some(img) => img.clone(),
            None => play_img.clone(),
        };
        render(idx, image)?;
    }
    Ok(())
}

fn set_playing(
    button: &mut Button,
    idx: usize,
    stop_img: &DynamicImage,
    render: &mut impl FnMut(usize, DynamicImage) -> Result<()>,
) -> Result<()> {
    button.playing = true;
    if let Some(img) = &button.image {
        render(idx, overlay_image(img, stop_img))?;
    } else {
        render(idx, stop_img.clone())?;
    }
    Ok(())
}

fn decode_file(path: &PathBuf) -> Result<Decoder<BufReader<File>>> {
    let file = BufReader::new(File::open(path)?);
    let source = Decoder::new(file)?;
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::thread::{self, JoinHandle};

    // Drain the real rodio queue in memory instead of opening an audio device.
    struct TestPlayer {
        player: Player,
        running: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
        file: PathBuf,
    }

    impl TestPlayer {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let file = std::env::temp_dir().join(format!(
                "dungeon-deck-test-{}-{}.wav",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            // A short mono 8 kHz PCM WAV containing silence.
            let mut wav = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\0\0\0\0".to_vec();
            wav[4..8].copy_from_slice(&(36u32 + 1600).to_le_bytes());
            wav[40..44].copy_from_slice(&1600u32.to_le_bytes());
            wav.resize(44 + 1600, 0);
            fs::write(&file, wav).unwrap();
            let (player, mut queue) = Player::new();
            let running = Arc::new(AtomicBool::new(true));
            let flag = running.clone();
            let worker = thread::spawn(move || {
                while flag.load(Ordering::Relaxed) {
                    for _ in 0..512 {
                        queue.next();
                    }
                    thread::sleep(Duration::from_millis(1));
                }
            });
            Self {
                player,
                running,
                worker: Some(worker),
                file,
            }
        }
    }

    impl Drop for TestPlayer {
        fn drop(&mut self) {
            self.running.store(false, Ordering::Relaxed);
            self.worker.take().unwrap().join().unwrap();
            let _ = fs::remove_file(&self.file);
        }
    }

    fn icon(color: [u8; 3]) -> DynamicImage {
        DynamicImage::ImageRgb8(ImageBuffer::from_pixel(2, 2, Rgb(color)))
    }

    fn sound_button(test: &TestPlayer) -> Button {
        let mut button = Button::default();
        button.config.sound = Some(test.file.clone());
        button.config.repeat = true;
        button
    }

    #[test]
    fn switching_audio_restores_previous_button() {
        let test = TestPlayer::new();
        let mut first = sound_button(&test);
        first.image = Some(icon([0, 0, 255]));
        let mut playlist = Button::default();
        playlist.config.repeat = true;
        playlist.playlist_contents = Some(vec![test.file.clone()]);
        let mut buttons = HashMap::from([(0, first), (1, playlist), (2, sound_button(&test))]);
        let play = icon([0, 255, 0]);
        let stop = icon([255, 0, 0]);
        let mut drawn = HashMap::new();
        let press = |idx,
                     buttons: &mut HashMap<usize, Button>,
                     drawn: &mut HashMap<usize, DynamicImage>| {
            let mut pressed = [0; 3];
            pressed[idx] = 1;
            handle_press(
                &test.player,
                buttons,
                &pressed,
                &None,
                &play,
                &stop,
                true,
                |idx, img| {
                    drawn.insert(idx, img);
                    Ok(())
                },
            )
            .unwrap();
        };
        press(0, &mut buttons, &mut drawn);
        assert!(buttons[&0].playing);
        press(1, &mut buttons, &mut drawn);
        assert!(!buttons[&0].playing);
        assert!(buttons[&1].playing);
        assert_eq!(drawn[&0].to_rgb8(), play.to_rgb8());
        press(2, &mut buttons, &mut drawn);
        assert!(!buttons[&1].playing);
        assert!(buttons[&2].playing);
        assert_eq!(drawn[&1].to_rgb8(), play.to_rgb8());
        press(0, &mut buttons, &mut drawn);
        assert!(buttons[&0].playing);
        assert!(!buttons[&2].playing);
        press(0, &mut buttons, &mut drawn);
        assert!(!buttons.values().any(|button| button.playing));
    }

    #[test]
    fn switching_with_play_icon_disabled_restores_custom_image() {
        let test = TestPlayer::new();
        let original = icon([0, 0, 255]);
        let mut first = sound_button(&test);
        first.image = Some(original.clone());
        let mut buttons = HashMap::from([(0, first), (1, sound_button(&test))]);
        let play = icon([0, 255, 0]);
        let stop = icon([255, 0, 0]);
        let mut drawn = HashMap::new();
        for pressed in [[1, 0], [0, 1]] {
            handle_press(
                &test.player,
                &mut buttons,
                &pressed,
                &None,
                &play,
                &stop,
                false,
                |idx, img| {
                    drawn.insert(idx, img);
                    Ok(())
                },
            )
            .unwrap();
        }
        assert_eq!(drawn[&0].to_rgb8(), original.to_rgb8());
        assert!(!buttons[&0].playing);
        assert!(buttons[&1].playing);
    }

    #[test]
    fn non_audio_or_invalid_audio_button_leaves_current_playback_unchanged() {
        let test = TestPlayer::new();
        let mut invalid = Button::default();
        invalid.config.sound = Some(test.file.with_extension("missing"));
        let mut buttons = HashMap::from([
            (0, sound_button(&test)),
            (1, Button::default()),
            (2, invalid),
        ]);
        let play = icon([0, 255, 0]);
        let stop = icon([255, 0, 0]);
        let mut rendered = Vec::new();
        {
            let mut press = |pressed: &[u8]| {
                handle_press(
                    &test.player,
                    &mut buttons,
                    pressed,
                    &None,
                    &play,
                    &stop,
                    true,
                    |idx, _| {
                        rendered.push(idx);
                        Ok(())
                    },
                )
            };
            press(&[1, 0, 0]).unwrap();
            press(&[0, 1, 0]).unwrap();
            assert!(press(&[0, 0, 1]).is_err());
        }
        assert_eq!(rendered, vec![0]);
        assert!(buttons[&0].playing);
        assert!(!buttons[&1].playing);
        assert!(!buttons[&2].playing);
    }
}
