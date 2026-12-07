//! Internet radio: built-in Ukrainian and Russian stations, and opening streams for
//! songbird.

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, ensure};
use reqwest::{
    Url,
    dns::{Addrs, Name, Resolve, Resolving},
    redirect,
};
use songbird::input::{
    AudioStreamError, HttpRequest, Input, MakePlayableError,
    codecs::{get_codec_registry, get_probe},
};
use symphonia::core::errors::Error as SymphoniaError;

/// Connecting to a stream and finding audio in it must not take longer than this.
const OPEN_TIMEOUT: Duration = Duration::from_secs(15);
/// A stream that sends nothing for this long has dropped. Songbird's mixer waits for
/// stream data, which holds up speech in the same channel too, so this is short
/// (the rare server that pauses longer after its first burst won't play).
const READ_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Station {
    pub name: &'static str,
    /// Shown next to the name when picking a station.
    pub genre: &'static str,
    pub country: Country,
    /// Other spellings to search by, e.g. the name in the other alphabet.
    keywords: &'static str,
    pub url: &'static str,
}

impl Station {
    /// How the station is suggested: "Hit FM — pop hits · Ukraine".
    pub fn label(&self) -> String {
        format!("{} — {} · {}", self.name, self.genre, self.country.name())
    }
}

/// Where a station broadcasts from. Some brands exist in both countries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Country {
    Ukraine,
    Russia,
}

impl Country {
    const ALL: [Country; 2] = [Country::Ukraine, Country::Russia];

    pub fn name(self) -> &'static str {
        match self {
            Country::Ukraine => "Ukraine",
            Country::Russia => "Russia",
        }
    }

    /// Words that find the country's stations.
    fn keywords(self) -> &'static str {
        match self {
            Country::Ukraine => "ukraine ukrainian україна украина ua",
            Country::Russia => "russia russian росія россия русский ru рф",
        }
    }
}

const fn ua(
    name: &'static str,
    genre: &'static str,
    keywords: &'static str,
    url: &'static str,
) -> Station {
    Station {
        name,
        genre,
        country: Country::Ukraine,
        keywords,
        url,
    }
}

const fn ru(
    name: &'static str,
    genre: &'static str,
    keywords: &'static str,
    url: &'static str,
) -> Station {
    Station {
        name,
        genre,
        country: Country::Russia,
        keywords,
        url,
    }
}

/// Streams checked on 2026-09-26: MP3, except the three `tvstitch.com` ones (AAC-LC).
/// Russian news stations are left out: they are state-run, and some are sanctioned.
#[rustfmt::skip]
pub const STATIONS: &[Station] = &[
    ua("Українське радіо", "news & talk · Suspilne", "ukrainske radio suspilne суспільне", "https://radio.ukr.radio/ur1-mp3"),
    ua("Радіо Промінь", "pop & talk · Suspilne", "radio promin suspilne суспільне", "https://radio.ukr.radio/ur2-mp3"),
    ua("Радіо Культура", "culture · Suspilne", "radio kultura suspilne суспільне", "https://radio.ukr.radio/ur3-mp3"),
    ua("Громадське радіо", "news & talk", "hromadske radio", "http://stream.hromadske.radio:8000/stream"),
    ua("Радіо НВ", "news & talk", "radio nv", "https://online-radio.nv.ua/radionv.mp3"),
    ua("Армія FM", "news & music", "armiia army fm", "https://icecast.armyfm.com.ua:8443/ArmyFM"),
    ua("Радіо Київ 98 FM", "news & music", "radio kyiv kiev 98fm", "https://cdn.vsnw.net:8943/kyiv_fm_128k"),
    ua("Hit FM", "pop hits", "хіт фм", "https://online.hitfm.ua/HitFM"),
    ua("Kiss FM", "dance", "кіс кісс фм", "https://online.kissfm.ua/KissFM"),
    ua("Radio ROKS", "rock", "радіо рокс", "https://online.radioroks.ua/RadioROKS"),
    ua("Наше Радіо", "pop hits", "nashe radio", "https://online.nasheradio.ua/NasheRadio"),
    ua("Мелодія FM", "romantic hits", "melodiia melodia fm", "https://online.melodiafm.ua/MelodiaFM"),
    ua("Radio Relax", "chill", "радіо релакс", "https://online.radiorelax.ua/RadioRelax"),
    ua("Radio Bayraktar", "Ukrainian music", "радіо байрактар", "https://online.radiobayraktar.ua/RadioBayraktar"),
    ua("Radio Jazz", "jazz", "радіо джаз", "https://online.radiojazz.ua/RadioJazz"),
    ua("Classic Radio", "classical", "класичне радіо класика", "https://online.classicradio.ua/ClassicRadio"),
    ua("Люкс FM", "pop hits", "lux fm", "https://lux.radio.tvstitch.com/kyiv/lux_adv_sd"),
    ua("Радіо Максимум", "pop & rock", "radio maximum", "https://lux.radio.tvstitch.com/kyiv/max_adv_sd"),
    ua("Nostalgie", "retro & lounge", "ностальжі", "https://lux.radio.tvstitch.com/kyiv/nst_adv_sd"),
    ua("NRJ Ukraine", "dance & pop", "енерджі energy", "https://cast.mediaonline.net.ua/nrj320"),
    ua("Авторадіо", "pop hits", "avtoradio", "https://cast.mediaonline.net.ua/avtoradio"),
    ua("Lounge FM", "lounge", "лаунж фм", "https://cast.mediaonline.net.ua/loungefm320"),
    ua("Радіо П'ятниця", "pop hits", "radio pyatnytsia friday", "https://cast.mediaonline.net.ua/radiopyatnica320"),
    ua("Radio Skovoroda", "indie & talk", "радіо сковорода", "http://stream.radioskovoroda.com:8000/radioskovoroda"),
    ua("Львівська хвиля", "pop hits · Lviv", "lvivska khvylia lviv wave", "http://onair.lviv.fm:8000/lviv.fm"),
    ru("Европа Плюс", "pop hits", "europa plus європа", "https://ep128.hostingradio.ru:8030/ep128"),
    ru("Русское Радио", "Russian pop", "russkoe radio російське", "https://rusradio.hostingradio.ru/rusradio128.mp3"),
    ru("Ретро FM", "retro hits", "retro fm", "https://retro.hostingradio.ru:8014/retro320.mp3"),
    ru("Радио Рекорд", "dance", "radio record", "https://radio-srv1.11one.ru/record192k.mp3"),
    ru("DFM", "dance", "дфм ди фм", "https://dfm.hostingradio.ru/dfm128.mp3"),
    ru("Хит FM", "pop hits", "hit fm", "https://hitfm.hostingradio.ru/hitfm128.mp3"),
    ru("Наше Радио", "Russian rock", "nashe radio", "https://nashe1.hostingradio.ru/nashe-128.mp3"),
    ru("Rock FM", "rock", "рок фм", "https://nashe1.hostingradio.ru/rock-128.mp3"),
    ru("Радио Максимум", "pop & rock", "radio maximum", "https://maximum.hostingradio.ru/maximum128.mp3"),
    ru("Радио Шансон", "chanson", "radio shanson chanson", "https://chanson.hostingradio.ru:8041/chanson128.mp3"),
    ru("Дорожное радио", "Russian pop & retro", "dorozhnoe radio дорожнє", "http://dorognoe.hostingradio.ru:8000/dorognoe"),
    ru("Радио 7", "easy listening", "radio 7 семь холмах", "https://radio7.hostingradio.ru:8040/radio7128.mp3"),
    ru("Радио Монте-Карло", "lounge & pop", "radio monte carlo монте карло", "https://montecarlo.hostingradio.ru/montecarlo128.mp3"),
    ru("Серебряный дождь", "pop & rock", "serebryany dozhd silver rain срібний дощ", "https://silverrain.hostingradio.ru/silver128.mp3"),
    ru("Радио Джаз", "jazz", "radio jazz", "https://nashe1.hostingradio.ru/jazz-128.mp3"),
    ru("Studio 21", "hip-hop", "студия студія", "https://icecast-studio21.cdnvideo.ru/S21cl_1r"),
    ru("Новое Радио", "Russian pop · St. Petersburg", "novoe radio нове радіо", "http://emgspb.hostingradio.ru/novoespb128.mp3"),
];

/// Stations whose name, genre, country or keywords contain every word of `query`,
/// ignoring case, in list order. An empty query matches every station.
pub fn search(query: &str) -> impl Iterator<Item = &'static Station> {
    let words: Vec<String> = query.split_whitespace().map(normalize).collect();
    STATIONS.iter().filter(move |station| {
        let text = normalize(&format!(
            "{} {} {} {}",
            station.name,
            station.genre,
            station.keywords,
            station.country.keywords()
        ));
        words.iter().all(|word| text.contains(word.as_str()))
    })
}

/// Up to `limit` stations for what is typed so far. Before anything is typed, the
/// first stations of each country, so that every country shows up.
pub fn suggest(query: &str, limit: usize) -> Vec<&'static Station> {
    if !query.trim().is_empty() {
        return search(query).take(limit).collect();
    }
    let per_country = limit.div_ceil(Country::ALL.len());
    Country::ALL
        .into_iter()
        .flat_map(|country| {
            STATIONS
                .iter()
                .filter(move |station| station.country == country)
                .take(per_country)
        })
        .take(limit)
        .collect()
}

/// The station named `query`, or else the first one [`search`] finds.
pub fn find(query: &str) -> Option<&'static Station> {
    let name = normalize(query.trim());
    if name.is_empty() {
        return None;
    }
    STATIONS
        .iter()
        .find(|station| normalize(station.name) == name)
        .or_else(|| search(query).next())
}

/// Lowercase, with the different apostrophes of names like "П'ятниця" made one.
fn normalize(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            '’' | 'ʼ' | '‘' | '`' => '\'',
            c => c,
        })
        .collect()
}

/// Whether `text` is a link to a stream rather than a station name.
pub fn is_link(text: &str) -> bool {
    ["http://", "https://"].iter().any(|scheme| {
        text.get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    })
}

/// The host of a link, to name it in replies without repeating the whole link (which
/// may carry an access token).
pub fn host(link: &str) -> Option<String> {
    Url::parse(link).ok()?.host_str().map(str::to_owned)
}

/// Opens radio streams.
pub struct Client {
    http: reqwest::Client,
}

impl Client {
    pub fn new() -> Result<Self> {
        // No overall timeout: a stream never finishes downloading.
        let http = reqwest::Client::builder()
            .user_agent(concat!("discord-tts-bot/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(READ_TIMEOUT)
            .dns_resolver(Arc::new(PublicAddresses))
            .redirect(redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 10 {
                    attempt.error("too many redirects")
                } else if is_local(attempt.url()) {
                    attempt.error("it redirects to the local network")
                } else {
                    attempt.follow()
                }
            }))
            .build()?;
        Ok(Self { http })
    }

    /// Connects to the stream at `url` and finds audio in it that songbird can play.
    pub async fn open(&self, url: &str) -> Result<Input> {
        let parsed = Url::parse(url).context("it isn't a valid link")?;
        ensure!(
            !is_local(&parsed),
            "links to the local network aren't allowed"
        );
        let input = Input::from(HttpRequest::new(self.http.clone(), url.to_owned()));
        tokio::time::timeout(
            OPEN_TIMEOUT,
            input.make_playable_async(get_codec_registry(), get_probe()),
        )
        .await
        .context("the stream didn't start in time")?
        .map_err(explain)
    }
}

/// Songbird's errors, reworded for people.
fn explain(err: MakePlayableError) -> anyhow::Error {
    match err {
        // The link is known to whoever asked, and may carry a token: leave it out.
        MakePlayableError::Create(AudioStreamError::Fail(err)) => {
            match err.downcast::<reqwest::Error>() {
                Ok(err) => anyhow::Error::new(err.without_url()),
                Err(err) => anyhow::Error::from_boxed(err),
            }
        }
        MakePlayableError::Parse(SymphoniaError::Unsupported(_)) => {
            anyhow!("it isn't an MP3 or AAC audio stream")
        }
        err => anyhow::Error::new(err),
    }
}

/// Resolves host names to public addresses only, so that links can't reach devices on
/// the network of the machine the bot runs on.
struct PublicAddresses;

impl Resolve for PublicAddresses {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|addr| is_public(addr.ip()))
                .collect();
            if addrs.is_empty() {
                return Err(format!("{} is on the local network", name.as_str()).into());
            }
            let addrs: Addrs = Box::new(addrs.into_iter());
            Ok(addrs)
        })
    }
}

/// Whether the link's host is an IP address that isn't public. Host names are checked
/// by [`PublicAddresses`] instead.
fn is_local(url: &Url) -> bool {
    url.host_str()
        .unwrap_or_default()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .is_ok_and(|ip| !is_public(ip))
}

fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [first, second, ..] = ip.octets();
            let carrier_nat = first == 100 && (64..128).contains(&second);
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || carrier_nat
                || first == 0)
        }
        IpAddr::V6(ip) => {
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local())
        }
    }
}

#[cfg(test)]
mod tests {
    use futures::{StreamExt, stream};

    use super::*;

    fn names(query: &str) -> Vec<&'static str> {
        search(query).map(|station| station.name).collect()
    }

    #[test]
    fn finds_stations_by_name_keyword_genre_or_country() {
        assert_eq!(find("hit fm").map(|s| s.name), Some("Hit FM"));
        assert_eq!(find("хіт").map(|s| s.name), Some("Hit FM"));
        assert_eq!(find("  радіо нв ").map(|s| s.name), Some("Радіо НВ"));
        assert_eq!(find("п’ятниця").map(|s| s.name), Some("Радіо П'ятниця"));
        assert_eq!(find("европа").map(|s| s.name), Some("Европа Плюс"));
        assert_eq!(names("jazz"), ["Radio Jazz", "Радио Джаз"]);
        assert_eq!(names("jazz russia"), ["Радио Джаз"]);
        assert_eq!(names("suspilne").len(), 3);
        assert_eq!(names("").len(), STATIONS.len());
        assert!(find("no such station").is_none());
        assert!(find(" ").is_none());
        for (query, country) in [("росія", Country::Russia), ("україна", Country::Ukraine)]
        {
            let count = STATIONS.iter().filter(|s| s.country == country).count();
            assert_eq!(names(query).len(), count, "{query}");
        }
    }

    #[test]
    fn same_brands_in_both_countries_stay_apart() {
        let country = |name| find(name).map(|s| s.country);
        assert_eq!(country("Наше Радіо"), Some(Country::Ukraine));
        assert_eq!(country("наше радио"), Some(Country::Russia));
        assert_eq!(country("Радіо Максимум"), Some(Country::Ukraine));
        assert_eq!(country("Радио Максимум"), Some(Country::Russia));
    }

    #[test]
    fn suggestions_before_typing_include_every_country() {
        let suggested = suggest("", 25);
        assert_eq!(suggested.len(), 25);
        for country in Country::ALL {
            assert!(
                suggested.iter().any(|s| s.country == country),
                "{country:?}"
            );
        }
        assert_eq!(suggest("dance", 2).len(), 2);
    }

    #[test]
    fn every_station_can_be_picked_from_the_list() {
        for station in STATIONS {
            // Picking a suggestion sends its name back.
            assert_eq!(find(station.name).map(|s| s.url), Some(station.url));
            assert!(is_link(station.url), "{}", station.name);
            // Discord limits a suggestion to 100 characters.
            let label = station.label();
            assert!(label.chars().count() <= 100, "{label}");
        }
    }

    #[test]
    fn tells_links_from_station_names() {
        assert!(is_link("https://radio.ukr.radio/ur1-mp3"));
        assert!(is_link("HTTP://example.com/stream"));
        assert!(!is_link("Hit FM"));
        assert!(!is_link("радіо"));
        assert_eq!(
            host("http://stream.hromadske.radio:8000/stream?token=x").as_deref(),
            Some("stream.hromadske.radio")
        );
    }

    #[test]
    fn spots_local_network_addresses() {
        let local = |url: &str| is_local(&Url::parse(url).unwrap());
        assert!(local("http://127.0.0.1:8000/stream"));
        assert!(local("http://192.168.1.1/"));
        assert!(local("http://100.64.0.1/"));
        assert!(local("http://[::1]/"));
        assert!(local("http://[::ffff:10.0.0.1]/"));
        assert!(!local("http://91.218.212.67:8000/stream"));
        // Names are checked when resolved.
        assert!(!local("http://localhost/"));
    }

    #[tokio::test]
    async fn refuses_to_open_local_network_links() {
        let client = Client::new().unwrap();
        for url in ["http://localhost:8000/stream", "http://192.168.0.1/stream"] {
            let Err(err) = client.open(url).await else {
                panic!("{url} was opened");
            };
            let err = format!("{err:#}");
            assert!(err.contains("local network"), "{url}: {err}");
            assert!(!err.contains(url), "the link is repeated: {err}");
        }
    }

    /// The bot hands these streams to songbird, so they must decode there, and keep
    /// coming after the burst that servers send first.
    #[tokio::test]
    #[ignore = "needs network access to the radio stations"]
    async fn every_station_streams_audio_songbird_can_play() {
        let client = Client::new().unwrap();
        let results: Vec<String> = stream::iter(STATIONS)
            .map(|station| async {
                let result = async {
                    let input = client.open(station.url).await?;
                    // Reading the stream blocks until data arrives.
                    tokio::task::spawn_blocking(|| decode(input, 10)).await?
                };
                match result.await {
                    Ok(format) => format!("ok   {}: {format}", station.name),
                    Err(err) => format!("FAIL {}: {err:#}", station.name),
                }
            })
            .buffered(8)
            .collect()
            .await;
        println!("{}", results.join("\n"));
        assert!(!results.iter().any(|result| result.starts_with("FAIL")));
    }

    /// Decodes `seconds` of audio and describes its format.
    fn decode(mut input: Input, seconds: usize) -> Result<String> {
        let started = std::time::Instant::now();
        let parsed = input.parsed_mut().context("the stream wasn't parsed")?;
        let params = parsed.decoder.codec_params().clone();
        let rate = params.sample_rate.context("no sample rate")?;
        let mut frames = 0;
        while frames < rate as usize * seconds {
            let packet = parsed.format.next_packet()?;
            frames += parsed.decoder.decode(&packet)?.frames();
        }
        let channels = params.channels.map_or(0, |channels| channels.count());
        let elapsed = started.elapsed().as_secs_f32();
        Ok(format!(
            "{rate} Hz, {channels} channel(s), {seconds} s of audio in {elapsed:.1} s"
        ))
    }
}
