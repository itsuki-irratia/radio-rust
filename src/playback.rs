use anyhow::{Context, Result, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use quick_xml::Reader;
use quick_xml::events::Event;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::read_utf8_file_limited;

const MAX_XSPF_BYTES: u64 = 4 * 1024 * 1024;
const MAX_XSPF_TRACKS: usize = 10_000;

pub fn resolve_effective_audio(
    base_volume: f64,
    base_mute: bool,
    overrides: crate::types::LiveOverrides,
) -> (f64, bool) {
    let volume = overrides.volume.unwrap_or(base_volume);
    let mute = overrides.mute.unwrap_or(base_mute);
    (volume, mute)
}

pub fn build_playbin_from_source(source: &str) -> Result<gst::Element> {
    let playbin = gst::ElementFactory::make("playbin")
        .build()
        .context("Could not create GStreamer playbin element")?;

    let uri = source_to_uri(source)?;
    playbin.set_property("uri", uri.as_str());

    Ok(playbin)
}

pub fn canonical_playback_source(source: &str) -> Result<String> {
    if is_remote_media_source(source) {
        return Ok(source.to_string());
    }
    if is_file_uri(source) {
        let path = file_uri_to_path(source)?;
        return canonical_path_source(&path);
    }

    canonical_path_source(Path::new(source))
}

fn canonical_path_source(path: &Path) -> Result<String> {
    if !path.exists() {
        bail!("File does not exist: {}", path.display());
    }
    if !path.is_file() {
        bail!("Path is not a file: {}", path.display());
    }

    Ok(path
        .canonicalize()
        .with_context(|| format!("Failed to canonicalize file {}", path.display()))?
        .display()
        .to_string())
}

pub fn validate_playback_source(source: &str) -> Result<()> {
    if is_remote_media_source(source) {
        return Ok(());
    }
    if is_file_uri(source) {
        let path = file_uri_to_path(source)?;
        validate_path_source(&path)?;
        return Ok(());
    }

    validate_path_source(Path::new(source))
}

fn validate_path_source(path: &Path) -> Result<()> {
    if !path.exists() {
        bail!("File does not exist: {}", path.display());
    }
    if !path.is_file() {
        bail!("Path is not a file: {}", path.display());
    }
    Ok(())
}

fn source_to_uri(source: &str) -> Result<String> {
    if is_remote_media_source(source) || is_file_uri(source) {
        return Ok(source.to_string());
    }

    let absolute = Path::new(source)
        .canonicalize()
        .with_context(|| format!("Failed to canonicalize file {source}"))?;
    gst::glib::filename_to_uri(absolute, None)
        .map(|uri| uri.to_string())
        .context("Failed to convert file path into URI")
}

pub fn is_remote_media_source(source: &str) -> bool {
    source.starts_with("http://") || source.starts_with("https://")
}

fn is_file_uri(source: &str) -> bool {
    source.starts_with("file://")
}

fn is_uri_media_source(source: &str) -> bool {
    is_remote_media_source(source) || is_file_uri(source)
}

fn file_uri_to_path(source: &str) -> Result<PathBuf> {
    gst::glib::filename_from_uri(source)
        .map(|(path, _hostname)| path)
        .with_context(|| format!("Failed to decode file URI {source}"))
}

pub fn is_xspf_source(source: &str) -> bool {
    !is_uri_media_source(source)
        && Path::new(source)
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("xspf"))
}

pub fn expand_playback_sources(source: &str) -> Result<Vec<String>> {
    if !is_xspf_source(source) {
        validate_playback_source(source)?;
        return Ok(vec![source.to_string()]);
    }

    let path = Path::new(source);
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let size = fs::metadata(path)
        .with_context(|| format!("Failed to inspect XSPF playlist {}", path.display()))?
        .len();
    if size > MAX_XSPF_BYTES {
        bail!(
            "XSPF playlist {} exceeds the {} byte limit",
            path.display(),
            MAX_XSPF_BYTES
        );
    }
    let raw = read_utf8_file_limited(path, MAX_XSPF_BYTES as usize, "XSPF playlist")?;
    let mut reader = Reader::from_str(&raw);
    reader.config_mut().trim_text(true);
    let mut locations = Vec::new();

    loop {
        match reader
            .read_event()
            .context("Failed to parse XSPF playlist")?
        {
            Event::Start(element) if element.local_name().as_ref() == b"location" => {
                let location = reader
                    .read_text(element.name())
                    .context("Failed to read XSPF location")?
                    .decode()
                    .context("Failed to decode XSPF location")?;
                if locations.len() == MAX_XSPF_TRACKS {
                    bail!("XSPF playlist {} exceeds the track limit", path.display());
                }
                let source = resolve_xspf_location(location.trim(), base_dir)?;
                locations.push(source);
            }
            Event::Eof => break,
            _ => {}
        }
    }

    if locations.is_empty() {
        bail!("XSPF playlist has no track locations: {}", path.display());
    }
    Ok(locations)
}

fn resolve_xspf_location(location: &str, base_dir: &Path) -> Result<String> {
    if is_remote_media_source(location) {
        return Ok(location.to_string());
    }
    if is_file_uri(location) {
        let path = file_uri_to_path(location)?;
        return canonical_path_source(&path);
    }

    let path = PathBuf::from(location);
    let path = if path.is_absolute() {
        path
    } else {
        base_dir.join(path)
    };
    canonical_playback_source(&path.display().to_string())
}
