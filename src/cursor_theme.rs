//! The pointers as an Xcursor theme, "Ferrite", in the user's icon folder.
//! Wayland apps name the pointer they want and we draw it (cursor.rs), but X11
//! apps and older toolkits load pictures from a theme: this gives them ours.

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU32, Ordering},
    },
};

use ferrite_ui::{Color, CursorIcon as I, cursor};

pub const NAME: &str = "Ferrite";

/// Sizes in the theme, as XCURSOR_SIZE counts them.
const SIZES: [u32; 4] = [20, 30, 40, 60];

/// Each pointer with the names X11 and CSS know it by. What isn't here comes
/// from Adwaita.
const POINTERS: &[(I, &[&str])] = &[
    (
        I::Default,
        &["default", "left_ptr", "arrow", "top_left_arrow"],
    ),
    (I::Text, &["text", "xterm", "ibeam"]),
    (I::VerticalText, &["vertical-text"]),
    (
        I::Pointer,
        &["pointer", "hand1", "hand2", "pointing_hand", "hand"],
    ),
    (I::Grab, &["grab", "openhand"]),
    (I::Grabbing, &["grabbing", "closedhand"]),
    (I::Move, &["move", "fleur", "all-scroll", "size_all"]),
    (
        I::EwResize,
        &[
            "ew-resize",
            "e-resize",
            "w-resize",
            "col-resize",
            "sb_h_double_arrow",
            "h_double_arrow",
            "left_side",
            "right_side",
            "size_hor",
        ],
    ),
    (
        I::NsResize,
        &[
            "ns-resize",
            "n-resize",
            "s-resize",
            "row-resize",
            "sb_v_double_arrow",
            "v_double_arrow",
            "top_side",
            "bottom_side",
            "size_ver",
        ],
    ),
    (
        I::NwseResize,
        &[
            "nwse-resize",
            "nw-resize",
            "se-resize",
            "top_left_corner",
            "bottom_right_corner",
            "size_fdiag",
        ],
    ),
    (
        I::NeswResize,
        &[
            "nesw-resize",
            "ne-resize",
            "sw-resize",
            "top_right_corner",
            "bottom_left_corner",
            "size_bdiag",
        ],
    ),
    (I::Crosshair, &["crosshair", "cross", "tcross", "cell"]),
    (
        I::NotAllowed,
        &["not-allowed", "no-drop", "crossed_circle", "forbidden"],
    ),
    (I::Wait, &["wait", "watch"]),
    (I::Progress, &["progress", "left_ptr_watch", "half-busy"]),
    (I::Copy, &["copy", "dnd-copy"]),
    (I::Help, &["help", "question_arrow", "whats_this"]),
    (I::ZoomIn, &["zoom-in"]),
    (I::ZoomOut, &["zoom-out"]),
];

/// Write the theme in `accent`, in the background. Apps load it as they start.
pub fn update(accent: u32) {
    static LATEST: AtomicU32 = AtomicU32::new(0);
    static WRITING: Mutex<()> = Mutex::new(());
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    LATEST.store(accent, Ordering::SeqCst);
    std::thread::spawn(move || {
        let _one_at_a_time = WRITING.lock();
        let dir = PathBuf::from(home).join(".local/share/icons").join(NAME);
        if let Err(e) = write(&dir, LATEST.load(Ordering::SeqCst)) {
            tracing::warn!("cursor theme: {e}");
        }
    });
}

fn write(dir: &Path, accent: u32) -> io::Result<()> {
    let cursors = dir.join("cursors");
    fs::create_dir_all(&cursors)?;
    // Replaced whole, so an app starting now never reads half a file.
    let put = |path: PathBuf, data: &[u8]| {
        let new = dir.join(".new");
        fs::write(&new, data)?;
        fs::rename(&new, path)
    };
    put(
        dir.join("index.theme"),
        b"[Icon Theme]\nName=Ferrite\nComment=Ferrite's pointers in the accent colour\nInherits=Adwaita\n",
    )?;
    for (icon, names) in POINTERS {
        put(cursors.join(names[0]), &xcursor(*icon, accent))?;
        for alias in &names[1..] {
            match std::os::unix::fs::symlink(names[0], cursors.join(alias)) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                _ => {}
            }
        }
    }
    Ok(())
}

/// An Xcursor file: a header, a table of contents, and an image per size.
fn xcursor(icon: I, accent: u32) -> Vec<u8> {
    const IMAGE: u32 = 0xfffd_0002;
    let words = |out: &mut Vec<u8>, w: &[u32]| {
        for v in w {
            out.extend(v.to_le_bytes());
        }
    };
    let mut out = b"Xcur".to_vec();
    let count = SIZES.len() as u32;
    words(&mut out, &[16, 0x10000, count]);
    let mut images = Vec::new();
    for size in SIZES {
        words(
            &mut out,
            &[IMAGE, size, 16 + 12 * count + images.len() as u32],
        );
        let scale = size as f64 / 20.0 * crate::cursor::BASE;
        let c = cursor::draw(icon, Color::hex(accent), scale as f32);
        let (x, y) = c.hotspot;
        words(
            &mut images,
            &[
                36,
                IMAGE,
                size,
                1,
                c.image.width,
                c.image.height,
                x as u32,
                y as u32,
                0,
            ],
        );
        // Premultiplied RGBA to the format's ARGB words (BGRA bytes).
        for p in c.image.data.as_chunks::<4>().0 {
            images.extend([p[2], p[1], p[0], p[3]]);
        }
    }
    out.extend(images);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_files_are_well_formed() {
        let f = xcursor(I::Text, 0xdf6a2b);
        let word = |at: usize| u32::from_le_bytes(f[at..at + 4].try_into().unwrap());
        assert_eq!(&f[..4], b"Xcur");
        let mut end = 16 + 12 * SIZES.len();
        for (i, size) in SIZES.iter().enumerate() {
            let at = word(16 + 12 * i + 8) as usize;
            assert_eq!((at, word(at + 8)), (end, *size));
            let (w, h) = (word(at + 16), word(at + 20));
            assert!(word(at + 24) < w && word(at + 28) < h);
            end = at + 36 + (w * h * 4) as usize;
        }
        assert_eq!(end, f.len());
    }

    #[test]
    fn theme_can_be_written_again() {
        let dir = std::env::temp_dir().join(format!("ferrite-cursors-{}", std::process::id()));
        write(&dir, 0xdf6a2b).unwrap();
        let old = fs::read(dir.join("cursors/xterm")).unwrap();
        write(&dir, 0x3b82c4).unwrap();
        assert_ne!(old, fs::read(dir.join("cursors/xterm")).unwrap());
        fs::remove_dir_all(dir).unwrap();
    }
}
