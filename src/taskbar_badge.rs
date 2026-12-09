use freya::winit::window::WindowId;

#[cfg(any(target_os = "macos", target_os = "windows"))]
use freya::prelude::WinitPlatformExt;

#[cfg(target_os = "windows")]
use freya::winit::platform::windows::WindowExtWindows;

pub fn set_unread_count(window_id: WindowId, count: usize) {
    #[cfg(target_os = "linux")]
    {
        let _ = window_id;
        linux::set_count(count);
    }

    #[cfg(target_os = "windows")]
    freya::prelude::Platform::get().with_window(window_id, move |window| {
        window.set_taskbar_icon(Some(render_icon(count)));
    });

    #[cfg(target_os = "macos")]
    freya::prelude::Platform::get().with_window(window_id, move |_| set_dock_badge(count));
}

pub fn clear() {
    #[cfg(target_os = "linux")]
    linux::set_count(0);
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{cell::RefCell, collections::HashMap};

    use dbus::{
        Message,
        arg::{RefArg, Variant},
        blocking::Connection,
        channel::Sender,
    };

    const LAUNCHER_ENTRY_ID: &str = "application://photon-mail.desktop";
    const LAUNCHER_ENTRY_PATH: &str = "/com/canonical/unity/launcherentry/0";
    const LAUNCHER_ENTRY_INTERFACE: &str = "com.canonical.Unity.LauncherEntry";

    thread_local! {
        static SESSION_CONNECTION: RefCell<Option<Connection>> = RefCell::new(None);
    }

    pub fn set_count(count: usize) {
        let count = launcher_count(count);
        let mut properties: HashMap<String, Variant<Box<dyn RefArg>>> = HashMap::new();
        properties.insert("count".to_string(), Variant(Box::new(count)));
        properties.insert("count-visible".to_string(), Variant(Box::new(count > 0)));

        let Ok(message) =
            Message::new_signal(LAUNCHER_ENTRY_PATH, LAUNCHER_ENTRY_INTERFACE, "Update")
        else {
            return;
        };
        let message = message.append2(LAUNCHER_ENTRY_ID.to_string(), properties);

        SESSION_CONNECTION.with(|connection| {
            let mut connection = connection.borrow_mut();
            if connection.is_none() {
                *connection = Connection::new_session().ok();
            }
            if let Some(connection) = connection.as_ref() {
                let _ = connection.send(message);
            }
        });
    }

    fn launcher_count(count: usize) -> i64 {
        count.min(i64::MAX as usize) as i64
    }

    #[cfg(test)]
    mod tests {
        use super::{LAUNCHER_ENTRY_ID, launcher_count};

        #[test]
        fn launcher_entry_uses_installed_desktop_file_id() {
            assert_eq!(LAUNCHER_ENTRY_ID, "application://photon-mail.desktop");
            assert_eq!(launcher_count(usize::MAX), i64::MAX);
        }

        #[test]
        fn launcher_count_uses_dbus_int64() {
            assert_eq!(std::any::type_name_of_val(&launcher_count(1)), "i64");
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn render_icon_image(count: usize) -> image::RgbaImage {
    const ICON_BYTES: &[u8] = include_bytes!("../assets/icon-bg.png");
    const ICON_SIZE: u32 = 256;

    let mut image = image::load_from_memory(ICON_BYTES)
        .expect("bundled taskbar icon must be a valid image")
        .resize_exact(ICON_SIZE, ICON_SIZE, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    if count > 0 {
        draw_count_badge(&mut image, count);
    }
    image
}

#[cfg(target_os = "windows")]
fn render_icon(count: usize) -> freya::winit::window::Icon {
    const ICON_SIZE: u32 = 256;

    freya::winit::window::Icon::from_rgba(render_icon_image(count).into_raw(), ICON_SIZE, ICON_SIZE)
        .expect("taskbar icon dimensions must be valid")
}

#[cfg(any(target_os = "windows", test))]
fn draw_count_badge(image: &mut image::RgbaImage, count: usize) {
    const CENTER: i32 = 207;
    const RADIUS: i32 = 48;
    const RED: image::Rgba<u8> = image::Rgba([224, 45, 70, 255]);
    const WHITE: image::Rgba<u8> = image::Rgba([255, 255, 255, 255]);
    const DIGITS: [[u8; 7]; 10] = [
        [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        [
            0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111,
        ],
        [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        [
            0b11111, 0b10000, 0b10000, 0b11110, 0b00001, 0b00001, 0b11110,
        ],
        [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b11100,
        ],
    ];
    const PLUS: [u8; 7] = [
        0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000,
    ];

    for y in CENTER - RADIUS..=CENTER + RADIUS {
        for x in CENTER - RADIUS..=CENTER + RADIUS {
            let dx = x - CENTER;
            let dy = y - CENTER;
            if dx * dx + dy * dy <= RADIUS * RADIUS {
                image.put_pixel(x as u32, y as u32, RED);
            }
        }
    }

    let text = if count > 99 {
        "99+".to_string()
    } else {
        count.to_string()
    };
    let scale = match text.len() {
        1 => 7,
        2 => 5,
        _ => 3,
    };
    let spacing = scale;
    let text_width = (text.len() as i32 * 5 + (text.len() as i32 - 1)) * scale;
    let left = CENTER - text_width / 2;
    let top = CENTER - 7 * scale / 2;

    for (character_index, character) in text.chars().enumerate() {
        let glyph = match character {
            '+' => &PLUS,
            digit => &DIGITS[digit.to_digit(10).unwrap() as usize],
        };
        let glyph_left = left + character_index as i32 * (5 * scale + spacing);
        for (row, bits) in glyph.iter().enumerate() {
            for column in 0..5 {
                if bits & (1 << (4 - column)) != 0 {
                    for y in 0..scale {
                        for x in 0..scale {
                            image.put_pixel(
                                (glyph_left + column * scale + x) as u32,
                                (top + row as i32 * scale + y) as u32,
                                WHITE,
                            );
                        }
                    }
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn set_dock_badge(count: usize) {
    use cocoa::{
        appkit::{NSApp, NSDockTile},
        base::{id, nil},
        foundation::NSString,
    };
    use objc::{sel, sel_impl};

    unsafe {
        let label = if count == 0 {
            nil
        } else {
            NSString::alloc(nil).init_str(&count.to_string())
        };
        let dock_tile: id = objc::msg_send![NSApp(), dockTile];
        dock_tile.setBadgeLabel_(label);
    }
}

#[cfg(test)]
mod tests {
    use super::render_icon_image;

    #[test]
    fn taskbar_icon_shows_and_caps_the_unread_count() {
        let no_badge = render_icon_image(0);
        let one_unread = render_icon_image(1);
        let many_unread = render_icon_image(100);
        let more_unread = render_icon_image(usize::MAX);

        assert_ne!(no_badge, one_unread);
        assert_eq!(many_unread, more_unread);
    }
}
