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
    playing: Option<Playback>,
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
                fade_out_ms: 0,
                topic: None,
                payload: None,
                playlist: None,
            },
            playing: None,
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
    #[serde(default)]
    fade_out_ms: u32,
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

fn write_overlayed(
    idx: usize,
    img: &DynamicImage,
    overlay_img: &DynamicImage,
    deck: &mut StreamDeck,
) -> Result<()> {
    let mut img = img.clone();
    imageops::overlay(&mut img, overlay_img, 0, 0);
    write_image(&idx, deck, img)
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
                &mut deck,
                config.playicon,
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
                    playing: None,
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
    deck: &mut StreamDeck,
    show_play_icon: bool,
) -> Result<()> {
    if let Some(idx) = pressed_idx(pressed) {
        debug!("Button {} pressed", idx);
        let button = buttons.get_mut(&idx).unwrap();
        if let Some(playback) = button.playing.take() {
            playback.stop(player);
            if let Some(img) = &button.image {
                if show_play_icon {
                    write_overlayed(idx, img, play_img, deck)?;
                } else {
                    write_image(&idx, deck, img.clone())?;
                }
            } else {
                write_image(&idx, deck, play_img.clone())?;
            }
        } else if let Some(playlist) = &button.playlist_contents {
            let files: Result<Vec<_>> = playlist.iter().map(decode_file).collect();
            let all = source::from_iter(files?);
            button.playing = Some(Playback::start(player, all, &button.config));
            set_playing(button, idx, stop_img, deck)?;
        } else if let Some(path) = &button.config.sound {
            let source = decode_file(path)?;
            debug!("Playing audio file {:?}", path);
            button.playing = Some(Playback::start(player, source, &button.config));
            set_playing(button, idx, stop_img, deck)?;
        }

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

enum Playback {
    Immediate,
    FadeOnStop(Arc<AtomicBool>),
}

impl Playback {
    fn start(player: &Player, sound: impl Source + Send + 'static, config: &ButtonConfig) -> Self {
        player.stop();
        if config.repeat {
            Self::append(player, sound.repeat_infinite(), config.fade_out_ms)
        } else {
            Self::append(player, sound, config.fade_out_ms)
        }
    }

    fn append(player: &Player, sound: impl Source + Send + 'static, fade_out_ms: u32) -> Self {
        if fade_out_ms == 0 {
            player.append(sound);
            return Self::Immediate;
        }

        // Fade only this source, leaving the deck responsive and the next sound at full volume.
        let duration = Duration::from_millis(fade_out_ms.into());
        let stop = Arc::new(AtomicBool::new(false));
        let requested = stop.clone();
        let sound: Box<dyn Source + Send> = Box::new(sound);
        player.append(
            sound.periodic_access(Duration::from_millis(5), move |sound| {
                if requested.swap(false, Ordering::Relaxed) {
                    let current = std::mem::replace(sound, Box::new(source::Empty::new()));
                    *sound = Box::new(current.fade_out(duration).take_duration(duration));
                }
            }),
        );
        Self::FadeOnStop(stop)
    }

    fn stop(self, player: &Player) {
        match self {
            Self::Immediate => player.stop(),
            Self::FadeOnStop(stop) => stop.store(true, Ordering::Relaxed),
        }
    }
}

fn set_playing(
    button: &Button,
    idx: usize,
    stop_img: &DynamicImage,
    deck: &mut StreamDeck,
) -> Result<()> {
    if let Some(img) = &button.image {
        write_overlayed(idx, img, stop_img, deck)?;
    } else {
        write_image(&idx, deck, stop_img.clone())?;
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
    use rodio::buffer::SamplesBuffer;

    // One sample per millisecond, consumed in memory without an audio device.
    fn samples() -> SamplesBuffer {
        SamplesBuffer::new(
            1.try_into().unwrap(),
            1000.try_into().unwrap(),
            vec![1.0; 20],
        )
    }

    #[test]
    fn stop_is_immediate_by_default_or_with_zero_duration() {
        for settings in ["", "fade-out-ms = 0"] {
            let config = toml::from_str(settings).unwrap();
            let (player, mut output) = Player::new();
            let playback = Playback::start(&player, samples(), &config);
            assert!(output.by_ref().take(5).all(|sample| sample == 1.0));
            playback.stop(&player);
            assert_eq!(output.next(), Some(0.0));
            assert!(player.empty());
        }
    }

    #[test]
    fn stop_fades_a_repeating_playlist_then_releases_the_player() {
        let config = toml::from_str("fade-out-ms = 10\nrepeat = true").unwrap();
        let (player, mut output) = Player::new();
        let playlist = source::from_iter([samples(), samples()]);
        let playback = Playback::start(&player, playlist, &config);
        assert!(output.by_ref().take(35).all(|sample| sample == 1.0));
        playback.stop(&player);
        let tail: Vec<_> = output.by_ref().take(11).collect();
        assert_eq!(tail[0], 1.0);
        assert_eq!(tail[5], 0.5);
        assert_eq!(tail[10], 0.0);
        assert!(tail.windows(2).all(|pair| pair[0] >= pair[1]));
        assert!(player.empty());
        assert_eq!(player.volume(), 1.0);
    }
}
