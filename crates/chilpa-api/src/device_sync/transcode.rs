use super::{failure, UiError};
use chilpa_sync::{Cancellation, Input};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    thread,
    time::Duration,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Conversion {
    #[default]
    Original,
    Aac,
    Mp3,
}

impl Conversion {
    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "original" => Some(Self::Original),
            "aac" => Some(Self::Aac),
            "mp3" => Some(Self::Mp3),
            _ => None,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Original => "original",
            Self::Aac => "aac",
            Self::Mp3 => "mp3",
        }
    }

    pub(super) fn extension(self) -> &'static str {
        match self {
            Self::Aac => "m4a",
            Self::Mp3 => "mp3",
            Self::Original => unreachable!(),
        }
    }

    fn encoder(self) -> &'static str {
        match self {
            Self::Aac => "aac",
            Self::Mp3 => "libmp3lame",
            Self::Original => unreachable!(),
        }
    }
}

pub(super) fn convert(
    inputs: &mut [Input],
    format: Conversion,
    cancel: &Cancellation,
    progress: &mut (dyn FnMut(chilpa_sync::ReviewProgress) + Send),
) -> Result<Option<tempfile::TempDir>, UiError> {
    if format == Conversion::Original || inputs.is_empty() {
        return Ok(None);
    }
    let directory = tempfile::tempdir().map_err(|error| {
        failure(
            chilpa_i18n::mark("Temporary conversion storage is unavailable."),
            error,
        )
    })?;
    let total = inputs.len();
    let selected_bytes = inputs.iter().try_fold(0u64, |total, input| {
        let size = fs::metadata(&input.source)
            .map_err(|error| {
                failure(
                    chilpa_i18n::mark("A selected audio file could not be read for conversion."),
                    error,
                )
            })?
            .len();
        total.checked_add(size).ok_or_else(|| {
            failure(
                chilpa_i18n::mark("The selected audio size is too large to convert."),
                input.source.display(),
            )
        })
    })?;
    for (index, input) in inputs.iter_mut().enumerate() {
        cancel.check().map_err(UiError::from)?;
        progress(chilpa_sync::ReviewProgress {
            stage: "transcoding",
            completed: index,
            total,
            current_path: input.title.clone(),
            selected_bytes,
        });

        let output = directory
            .path()
            .join(format!("{index:08}.{}", format.extension()));
        let diagnostics = directory.path().join(format!("{index:08}.log"));
        convert_one(input, &output, &diagnostics, format, cancel)?;
        input.source = output;
        input.force_hash = true;
    }
    progress(chilpa_sync::ReviewProgress {
        stage: "transcoding",
        completed: total,
        total,
        current_path: String::new(),
        selected_bytes,
    });
    Ok(Some(directory))
}

fn convert_one(
    input: &Input,
    output: &Path,
    diagnostics: &Path,
    format: Conversion,
    cancel: &Cancellation,
) -> Result<(), UiError> {
    let stderr = File::create(diagnostics).map_err(|error| {
        failure(
            chilpa_i18n::mark("Temporary conversion storage is unavailable."),
            error,
        )
    })?;
    let mut command = Command::new("ffmpeg");
    let aac = format == Conversion::Aac;
    if aac {
        command.arg("-hide_banner");
    }
    command
        .args(["-nostdin", "-v", "error", "-y", "-i"])
        .arg(&input.source)
        .args(["-map", "0:a:0", "-map_metadata", if aac { "-1" } else { "0" }, "-vn", "-c:a"])
        .arg(format.encoder());
    if aac {
        command.args(["-profile:a", "aac_low", "-ar", "44100"]);
    }
    command.args(["-b:a", "256k"]);
    if aac {
        command.args(["-movflags", "+faststart"]);
    }
    command
        .arg("-metadata")
        .arg(format!("title={}", input.title))
        .arg("-metadata")
        .arg(format!("artist={}", input.artist))
        .arg("-metadata")
        .arg(format!("album={}", input.album));
    if !aac {
        command.args(["-metadata", "creation_time=1970-01-01T00:00:00Z"]);
    }
    if input.track_number > 0 {
        command
            .arg("-metadata")
            .arg(format!("track={}", input.track_number));
    }
    if aac {
        for (key, value) in [("date", &input.date), ("genre", &input.genre)] {
            if let Some(value) = value.as_deref().filter(|value| !value.trim().is_empty()) {
                command.arg("-metadata").arg(format!("{key}={value}"));
            }
        }
    }
    let mut child = command
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .map_err(|error| {
            let message = if error.kind() == std::io::ErrorKind::NotFound {
                chilpa_i18n::mark("FFmpeg is required for audio conversion. Install FFmpeg and try again.")
            } else {
                chilpa_i18n::mark("FFmpeg could not be started for audio conversion.")
            };
            failure(
                message,
                error,
            )
        })?;

    let status = wait_for_ffmpeg(&mut child, cancel)?;
    if !status.success() {
        let detail = read_diagnostics(diagnostics).map_err(|error| {
            failure(
                chilpa_i18n::mark("FFmpeg failed and its diagnostic output could not be read."),
                format!("{status:?}: {error}"),
            )
        })?;
        return Err(failure(
            chilpa_i18n::mark("FFmpeg could not convert a selected audio file."),
            if detail.is_empty() {
                format!("{status:?}")
            } else {
                detail
            },
        ));
    }
    let metadata = fs::metadata(output).map_err(|error| {
        failure(
            chilpa_i18n::mark("FFmpeg did not create the converted audio file."),
            error,
        )
    })?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(failure(
            chilpa_i18n::mark("FFmpeg produced no converted audio file."),
            input.source.display(),
        ));
    }
    Ok(())
}

fn wait_for_ffmpeg(child: &mut Child, cancel: &Cancellation) -> Result<ExitStatus, UiError> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if cancel.check().is_err() => {
                if let Err(kill_error) = child.kill() {
                    if child.try_wait().map_err(|error| {
                        failure(
                            chilpa_i18n::mark("Could not check the FFmpeg conversion process."),
                            error,
                        )
                    })?.is_none() {
                        return Err(failure(
                            chilpa_i18n::mark("Could not stop the FFmpeg conversion process."),
                            kill_error,
                        ));
                    }
                }
                child.wait().map_err(|error| {
                    failure(
                        chilpa_i18n::mark("Could not stop the FFmpeg conversion process."),
                        error,
                    )
                })?;
                return Err(UiError::from(chilpa_sync::Error::Cancelled));
            }
            Ok(None) => thread::sleep(Duration::from_millis(100)),
            Err(error) => {
                let cleanup = match child.kill() {
                    Ok(()) => child.wait().map(|_| ()),
                    Err(kill_error) => Err(kill_error),
                };
                return Err(failure(
                    chilpa_i18n::mark("Could not check the FFmpeg conversion process."),
                    match cleanup {
                        Ok(()) => error.to_string(),
                        Err(cleanup_error) => format!("{error}; {cleanup_error}"),
                    },
                ));
            }
        }
    }
}

fn read_diagnostics(path: &Path) -> std::io::Result<String> {
    const LIMIT: u64 = 8192;
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(LIMIT)))?;
    let mut bytes = Vec::with_capacity(length.min(LIMIT) as usize);
    file.take(LIMIT).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_keys_are_explicit_and_unknown_values_are_rejected() {
        assert_eq!(Conversion::from_key("original"), Some(Conversion::Original));
        assert_eq!(Conversion::from_key("aac"), Some(Conversion::Aac));
        assert_eq!(Conversion::from_key("mp3"), Some(Conversion::Mp3));
        assert_eq!(Conversion::from_key("flac"), None);
        assert_eq!(Conversion::Aac.key(), "aac");
        assert_eq!(Conversion::Mp3.key(), "mp3");
    }

    #[test]
    fn conversion_stages_encoded_files_without_changing_originals() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.wav");
        let generated = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=0.1",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&source)
            .output();
        let Ok(generated) = generated else {
            eprintln!("ffmpeg unavailable; conversion integration test skipped");
            return;
        };
        if !generated.status.success() {
            eprintln!("ffmpeg cannot generate the test fixture; conversion test skipped");
            return;
        }

        for (format, encoder, extension) in [
            (Conversion::Aac, "aac", "m4a"),
            (Conversion::Mp3, "libmp3lame", "mp3"),
        ] {
            if !has_encoder(encoder) {
                eprintln!("ffmpeg encoder {encoder} unavailable; that conversion check skipped");
                continue;
            }
            let mut inputs = vec![Input {
                id: format.key().into(),
                source: source.clone(),
                artist: "Test artist".into(),
                album: "Test album".into(),
                title: "Test track".into(),
                track_number: 1,
                date: None,
                genre: None,
                force_hash: false,
            }];
            let staged = convert(
                &mut inputs,
                format,
                &Cancellation::default(),
                &mut |_| {},
            )
            .unwrap()
            .unwrap();
            assert!(source.is_file(), "conversion must leave the original intact");
            assert!(inputs[0].source.starts_with(staged.path()));
            assert_eq!(
                inputs[0].source.extension().and_then(|value| value.to_str()),
                Some(extension)
            );
            assert!(inputs[0].force_hash);
            assert!(fs::metadata(&inputs[0].source).unwrap().len() > 0);
        }
    }

    fn has_encoder(encoder: &str) -> bool {
        let Ok(output) = Command::new("ffmpeg").args(["-hide_banner", "-encoders"]).output() else {
            return false;
        };
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        text.lines()
            .any(|line| line.split_whitespace().nth(1) == Some(encoder))
    }
}
