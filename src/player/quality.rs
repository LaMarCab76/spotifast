//! Nominal source format inferred from the pinned librespot selector.
//!
//! This is deliberately not a stream measurement. Review the order against
//! resolve_remote_track whenever the dependency revision changes.

use librespot_metadata::audio::{AudioFileFormat as Format, AudioItem, UniqueFields};
use librespot_playback::config::Bitrate;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InferredFormat {
    pub codec: &'static str,
    pub kbps: u16,
}

impl InferredFormat {
    pub fn label(self, locale: crate::i18n::Locale) -> String {
        crate::i18n::gettext(locale, "{codec} {bitrate} kbps (inferred)")
            .replace("{codec}", self.codec)
            .replace("{bitrate}", &self.kbps.to_string())
    }
}

/// Evidence belongs to one loaded occurrence, and becomes visible only
/// after its Playing/Paused event has confirmed the start position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InferredQuality {
    pub uri: String,
    pub sequence: u64,
    pub format: InferredFormat,
    pub confirmed: bool,
}

fn preference(bitrate: Bitrate) -> [Format; 7] {
    use Format::*;
    match bitrate {
        Bitrate::Bitrate96 => [
            OGG_VORBIS_96,
            MP3_96,
            OGG_VORBIS_160,
            MP3_160,
            MP3_256,
            OGG_VORBIS_320,
            MP3_320,
        ],
        Bitrate::Bitrate160 => [
            OGG_VORBIS_160,
            MP3_160,
            OGG_VORBIS_96,
            MP3_96,
            MP3_256,
            OGG_VORBIS_320,
            MP3_320,
        ],
        Bitrate::Bitrate320 => [
            OGG_VORBIS_320,
            MP3_320,
            MP3_256,
            OGG_VORBIS_160,
            MP3_160,
            OGG_VORBIS_96,
            MP3_96,
        ],
    }
}

fn selected(bitrate: Bitrate, available: impl Fn(Format) -> bool) -> Option<InferredFormat> {
    use Format::*;
    let format = preference(bitrate)
        .into_iter()
        .find(|format| available(*format))?;
    let (codec, kbps) = match format {
        OGG_VORBIS_96 => ("Vorbis", 96),
        OGG_VORBIS_160 => ("Vorbis", 160),
        OGG_VORBIS_320 => ("Vorbis", 320),
        MP3_96 => ("MP3", 96),
        MP3_160 => ("MP3", 160),
        MP3_256 => ("MP3", 256),
        MP3_320 => ("MP3", 320),
        _ => return None,
    };
    Some(InferredFormat { codec, kbps })
}

pub(super) fn infer(item: &AudioItem, bitrate: Bitrate) -> Option<InferredFormat> {
    if matches!(&item.unique_fields, UniqueFields::Local { .. }) {
        return None;
    }
    selected(bitrate, |format| item.files.contains_key(&format))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_contract_is_pinned_to_the_reviewed_playback_revision() {
        let lock = include_str!("../../Cargo.lock");
        let package = lock
            .split("[[package]]")
            .find(|p| p.contains("name = \"librespot-playback\"\n"))
            .unwrap();
        assert!(package.contains("rev=3ba977f1f918582edce566cfc16617f8eccdfb1e#3ba977f1f918582edce566cfc16617f8eccdfb1e"), "review the inferred format selector before updating librespot");
    }

    #[test]
    fn selection_uses_the_actual_bitrate_and_ordered_fallbacks() {
        use Format::*;
        for bitrate in [Bitrate::Bitrate96, Bitrate::Bitrate160, Bitrate::Bitrate320] {
            let order = preference(bitrate);
            for start in 0..order.len() {
                let available = &order[start..];
                let expected = selected(bitrate, |f| f == order[start]).unwrap();
                assert_eq!(
                    selected(bitrate, |f| available.contains(&f)),
                    Some(expected)
                );
            }
        }
        assert_eq!(
            selected(Bitrate::Bitrate320, |f| [MP3_256, OGG_VORBIS_160]
                .contains(&f)),
            Some(InferredFormat {
                codec: "MP3",
                kbps: 256
            })
        );
        assert_eq!(
            selected(Bitrate::Bitrate96, |f| f == OGG_VORBIS_320)
                .unwrap()
                .kbps,
            320
        );
        assert_eq!(
            selected(Bitrate::Bitrate160, |f| f == MP3_320)
                .unwrap()
                .kbps,
            320
        );
        assert!(selected(Bitrate::Bitrate320, |f| [FLAC_FLAC, AAC_320].contains(&f)).is_none());
        assert!(selected(Bitrate::Bitrate320, |_| false).is_none());
    }

    #[test]
    fn label_always_names_the_inference() {
        let format = InferredFormat {
            codec: "MP3",
            kbps: 256,
        };
        assert_eq!(
            format.label(crate::i18n::Locale::English),
            "MP3 256 kbps (inferred)"
        );
    }
}
