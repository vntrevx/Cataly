//! The two images the ops room uploads: the embedded artwork, or the owner's own files from
//! `[ops] banner` and `[ops] thumbnail`. A file is used as it is when it is a PNG or JPEG of at
//! most [`MAX_BYTES`]; otherwise the embedded image is uploaded and the reason is told once.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use super::render::{BANNER, BANNER_STEM, THUMB, THUMB_STEM};
use crate::config::ops::OpsSettings;
use crate::sys::fs::{FsError, read_bounded};

/// The largest image uploaded: 8 MiB, under Discord's 10 MiB upload limit.
pub(crate) const MAX_BYTES: u64 = 8 << 20;

static BANNER_BYTES: &[u8] = include_bytes!("../../../assets/panel-banner.jpg");
static THUMB_BYTES: &[u8] = include_bytes!("../../../assets/panel-thumb.jpg");

/// The formats Discord shows as an image that the hub takes, told by the first bytes rather than
/// the file name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Png,
    Jpeg,
}

impl Format {
    fn of(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.starts_with(b"\xFF\xD8\xFF") {
            Some(Self::Jpeg)
        } else {
            None
        }
    }

    fn ext(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
        }
    }

    fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }
}

/// One image as a message uploads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Image {
    /// The attachment name: the role's stem and the format's extension, so Discord shows the
    /// image as what it is (`panel-banner.png`).
    pub(crate) name: String,
    pub(crate) bytes: Cow<'static, [u8]>,
    pub(crate) mime: &'static str,
    /// The owner's file this came from; `None` for the embedded artwork.
    pub(crate) file: Option<PathBuf>,
    /// See [`Image::digest`]; worked out once, when the image is read.
    digest: String,
}

/// What the files `[ops]` names are on disk, without reading their bytes: each one's volume,
/// identity, length and times. An unchanged pair is not read again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stamp([Option<(PathBuf, Option<[u64; 5]>)>; 2]);

impl Stamp {
    pub(crate) fn of(settings: &OpsSettings) -> Self {
        let one = |file: &Option<PathBuf>| {
            let file = file.as_deref()?;
            let found = expand(file).as_deref().and_then(file_stamp);
            Some((file.to_path_buf(), found))
        };
        Self([one(&settings.banner), one(&settings.thumbnail)])
    }
}

#[cfg(unix)]
fn file_stamp(path: &Path) -> Option<[u64; 5]> {
    use std::os::unix::fs::MetadataExt as _;

    let m = std::fs::metadata(path).ok()?;
    Some([
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime().cast_unsigned(),
        m.mtime_nsec().cast_unsigned(),
    ])
}

#[cfg(windows)]
fn file_stamp(path: &Path) -> Option<[u64; 5]> {
    // Ask the opened file, not a pathname or timestamp alone: a replacement on the same
    // volume can have the same size and timestamps without being the same file.
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let info = winapi_util::file::information(&file).ok()?;
    Some([
        info.volume_serial_number(),
        info.file_index(),
        file.metadata().ok()?.len(),
        info.last_write_time()?,
        info.creation_time()?,
    ])
}

/// The panel's banner and the alerts' thumbnail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Media {
    pub(crate) banner: Image,
    pub(crate) thumbnail: Image,
}

impl Default for Media {
    fn default() -> Self {
        Self {
            banner: embedded(BANNER, BANNER_BYTES),
            thumbnail: embedded(THUMB, THUMB_BYTES),
        }
    }
}

impl Media {
    /// The images `[ops]` names, with the embedded artwork for each one that is unset, missing,
    /// unreadable, over [`MAX_BYTES`] or not a PNG or JPEG. The second part says, once per
    /// [`Media::load`] call, why a configured file was not used.
    pub(crate) fn load(settings: &OpsSettings) -> (Self, Vec<String>) {
        let mut complaints = Vec::new();
        let banner = image(
            "banner",
            BANNER,
            BANNER_STEM,
            BANNER_BYTES,
            settings.banner.as_deref(),
            &mut complaints,
        );
        let thumbnail = image(
            "thumbnail",
            THUMB,
            THUMB_STEM,
            THUMB_BYTES,
            settings.thumbnail.as_deref(),
            &mut complaints,
        );
        (Self { banner, thumbnail }, complaints)
    }
}

impl Image {
    /// What this image is, by name and bytes: empty for the embedded artwork, so a message that
    /// shows it never counts as changed and an unset key never uploads anything again.
    pub(crate) fn digest(&self) -> String {
        self.digest.clone()
    }
}

/// The digest of an owner's image, by its attachment name and bytes.
fn digest_of(name: &str, bytes: &[u8]) -> String {
    let mut text = String::new();
    let _ = writeln!(text, "{name} {}", crate::config::sha256_hex(bytes));
    crate::config::sha256_hex(text.as_bytes())
}

/// What `cataly config check` says about the images `[ops]` names: each file it cannot use and the
/// embedded image shown instead. The configuration stays valid.
pub(crate) fn warnings(settings: &OpsSettings) -> Vec<String> {
    Media::load(settings).1
}

/// The embedded artwork under the name it ships as.
fn embedded(name: &'static str, bytes: &'static [u8]) -> Image {
    Image {
        name: name.to_string(),
        bytes: Cow::Borrowed(bytes),
        mime: "image/jpeg",
        file: None,
        digest: String::new(),
    }
}

/// The owner's image when it can be used, else the embedded one with the reason added.
fn image(
    key: &str,
    embedded_name: &'static str,
    stem: &'static str,
    embedded_bytes: &'static [u8],
    file: Option<&Path>,
    complaints: &mut Vec<String>,
) -> Image {
    let Some(file) = file else {
        return embedded(embedded_name, embedded_bytes);
    };
    match read(file) {
        Ok((format, bytes)) => {
            let name = format!("{stem}.{}", format.ext());
            Image {
                digest: digest_of(&name, &bytes),
                name,
                bytes: Cow::Owned(bytes),
                mime: format.mime(),
                file: Some(file.to_path_buf()),
            }
        }
        Err(why) => {
            complaints.push(format!(
                "[ops] {key} {}: {why}; the embedded image is used",
                file.display()
            ));
            embedded(embedded_name, embedded_bytes)
        }
    }
}

/// The bytes of a PNG or JPEG file of at most [`MAX_BYTES`].
fn read(file: &Path) -> Result<(Format, Vec<u8>), String> {
    let path = expand(file).ok_or(if cfg!(windows) {
        "neither HOME nor USERPROFILE is set to an absolute path"
    } else {
        "HOME is not set to an absolute path"
    })?;
    // A link to the owner's image is theirs too, so the link is followed.
    let before = std::fs::metadata(&path).map_err(|e| e.kind().to_string())?;
    if !before.is_file() {
        return Err("not a regular file".into());
    }
    if before.len() > MAX_BYTES {
        return Err(format!("larger than {} MiB", MAX_BYTES >> 20));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;

        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed());
    }
    let file = options.open(&path).map_err(|e| e.kind().to_string())?;
    let meta = file.metadata().map_err(|e| e.kind().to_string())?;
    let regular = meta.is_file();
    #[cfg(windows)]
    let regular = regular
        && winapi_util::file::typ(&file)
            .map_err(|e| e.kind().to_string())?
            .is_disk();
    if !regular {
        return Err("not a regular file".into());
    }
    let bytes = read_bounded(&path, file, meta.len(), MAX_BYTES).map_err(|e| match e {
        FsError::TooLarge { .. } => format!("larger than {} MiB", MAX_BYTES >> 20),
        FsError::Io { source, .. } => source.kind().to_string(),
        FsError::NotPrivate { .. } => e.to_string(),
    })?;
    let format = Format::of(&bytes).ok_or("not a PNG or JPEG image")?;
    Ok((format, bytes))
}

fn home() -> Option<PathBuf> {
    #[cfg(unix)]
    let home = std::env::var_os("HOME");
    #[cfg(windows)]
    let home = ["HOME", "USERPROFILE"]
        .into_iter()
        .find_map(|var| std::env::var_os(var).filter(|dir| Path::new(dir).is_absolute()));
    home.map(PathBuf::from)
}

/// `~/…` from the hub's home folder; every other path as it is.
fn expand(path: &Path) -> Option<PathBuf> {
    let rest = path.to_str().and_then(|p| {
        let rest = p.strip_prefix("~/");
        #[cfg(windows)]
        let rest = rest.or_else(|| p.strip_prefix("~\\"));
        rest
    });
    let Some(rest) = rest else {
        return Some(path.to_path_buf());
    };
    Some(home()?.join(rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::fs::tests::scratch;

    /// A JPEG header and a byte that tells it from the embedded one.
    const JPEG: &[u8] = b"\xFF\xD8\xFF\xE0a custom banner";
    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";

    fn settings(banner: Option<&Path>, thumbnail: Option<&Path>) -> OpsSettings {
        OpsSettings {
            banner: banner.map(Path::to_path_buf),
            thumbnail: thumbnail.map(Path::to_path_buf),
            ..OpsSettings::default()
        }
    }

    fn write(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn unset_images_are_the_embedded_artwork() {
        let media = Media::default();
        assert_eq!(media.banner.name, "panel-banner.jpg");
        assert_eq!(media.thumbnail.name, "panel-thumb.jpg");
        assert_eq!(media.banner.mime, "image/jpeg");
        assert!(media.banner.bytes.starts_with(b"\xFF\xD8\xFF"));
        assert_eq!(media.banner.digest(), "");
        assert_eq!(media.thumbnail.digest(), "");
        let (loaded, complaints) = Media::load(&OpsSettings::default());
        assert_eq!(loaded, media);
        assert_eq!(complaints, Vec::<String>::new());
    }

    #[test]
    fn the_owner_s_images_keep_their_format_in_the_name() {
        let dir = scratch("ops-media-name");
        let png = write(&dir, "banner.png", PNG);
        let jpg = write(&dir, "thumb.jpg", JPEG);
        let (media, complaints) = Media::load(&settings(Some(&png), Some(&jpg)));
        assert!(complaints.is_empty(), "{complaints:?}");
        assert_eq!(media.banner.name, "panel-banner.png");
        assert_eq!(media.banner.mime, "image/png");
        assert_eq!(media.banner.bytes.as_ref(), PNG);
        assert_eq!(media.banner.file.as_deref(), Some(png.as_path()));
        assert_eq!(media.thumbnail.name, "panel-thumb.jpg");
        assert_eq!(media.thumbnail.mime, "image/jpeg");
        assert_eq!(media.thumbnail.bytes.as_ref(), JPEG);
        assert_ne!(media.banner.digest(), "");
        assert_ne!(media.thumbnail.digest(), "");
    }

    #[test]
    fn a_bad_file_falls_back_to_the_embedded_image_with_the_reason() {
        let dir = scratch("ops-media-bad");
        let text = write(&dir, "banner.txt", b"not an image at all");
        let too_big = usize::try_from(MAX_BYTES + 1).unwrap();
        let big = write(&dir, "big.png", &vec![b'\x89'; too_big]);
        let missing = dir.join("gone.jpg");
        let dir = scratch("ops-media-dir");
        let folder = dir.to_path_buf();
        for (path, reason) in [
            (&text, Some("not a PNG or JPEG image")),
            (&big, Some("larger than 8 MiB")),
            (&missing, None),
            (&folder, Some("not a regular file")),
        ] {
            let (media, complaints) = Media::load(&settings(Some(path), None));
            assert_eq!(media, Media::default(), "{}", path.display());
            assert_eq!(media.banner.digest(), "");
            assert_eq!(complaints.len(), 1, "{complaints:?}");
            let told = &complaints[0];
            assert!(told.contains(&path.display().to_string()), "{told}");
            assert!(told.contains("the embedded image is used"), "{told}");
            if let Some(reason) = reason {
                assert!(told.contains(reason), "{told}");
            }
        }
    }

    #[test]
    fn a_custom_image_of_the_embedded_format_still_changes_the_digest() {
        let dir = scratch("ops-media-digest");
        let jpg = write(&dir, "banner.jpg", JPEG);
        let (custom, _) = Media::load(&settings(Some(&jpg), None));
        assert_eq!(custom.banner.name, "panel-banner.jpg");
        assert_ne!(custom.banner.digest(), Media::default().banner.digest());
        assert_eq!(
            custom.banner.digest(),
            Media::load(&settings(Some(&jpg), None)).0.banner.digest()
        );
    }

    #[test]
    fn replacing_the_image_with_the_same_size_and_mtime_invalidates_the_stamp() {
        let dir = scratch("ops-media-replace");
        let banner = write(&dir, "banner.jpg", b"\xFF\xD8\xFFold");
        let settings = settings(Some(&banner), None);
        let original = Stamp::of(&settings);
        assert_eq!(original, Stamp::of(&settings));

        let replacement = write(&dir, "next.jpg", b"\xFF\xD8\xFFnew");
        let meta = std::fs::metadata(&banner).unwrap();
        let times = std::fs::FileTimes::new().set_modified(meta.modified().unwrap());
        #[cfg(windows)]
        let times = {
            use std::os::windows::fs::FileTimesExt as _;

            times.set_created(meta.created().unwrap())
        };
        std::fs::OpenOptions::new()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_times(times)
            .unwrap();
        std::fs::rename(replacement, banner).unwrap();

        assert_ne!(original, Stamp::of(&settings));
        let (loaded, complaints) = Media::load(&settings);
        assert!(complaints.is_empty(), "{complaints:?}");
        assert_eq!(loaded.banner.bytes.as_ref(), b"\xFF\xD8\xFFnew");
    }

    #[test]
    fn a_tilde_path_is_from_the_hub_s_home() {
        assert_eq!(
            expand(Path::new("~/skin/b.jpg")),
            home().map(|h| h.join("skin/b.jpg"))
        );
        #[cfg(windows)]
        assert_eq!(
            expand(Path::new(r"~\skin\b.jpg")),
            home().map(|h| h.join(r"skin\b.jpg"))
        );
        assert_eq!(
            expand(Path::new("/srv/b.jpg")),
            Some(PathBuf::from("/srv/b.jpg"))
        );
    }
}
