//! The Onyx Drop page: on or off, the codes an iPhone scans (to add the
//! shortcut, and to pair with this PC), and where received files go.

use std::net::{IpAddr, UdpSocket};
use std::path::PathBuf;

use eframe::egui::{self, Color32, RichText};
use islet_core::onyx_drop as protocol;

use crate::ui::{card, divider, header, row, toggle, MUTED};
use crate::SettingsApp;

/// This PC's address on the local network: the one its traffic leaves from.
/// Connecting a UDP socket sends nothing; it only picks the route.
fn local_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:53").ok()?;
    let address = socket.local_addr().ok()?.ip();
    (!address.is_unspecified() && protocol::is_local(address)).then_some(address)
}

/// Downloads › Onyx Drop, wherever Downloads is (the island saves there).
fn received_folder() -> PathBuf {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    // SAFETY: the returned string is copied, then freed with CoTaskMemFree.
    let known = unsafe {
        SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None).ok().and_then(|path| {
            let folder = path.to_string().ok().map(PathBuf::from);
            CoTaskMemFree(Some(path.0 as *const _));
            folder
        })
    };
    let downloads = known.or_else(|| std::env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join("Downloads")));
    downloads.unwrap_or_default().join(protocol::FOLDER)
}

/// A QR code, drawn as squares on white with the quiet border scanners want.
fn qr(ui: &mut egui::Ui, text: &str, size: f32) {
    let Ok(code) = qrcode::QrCode::new(text.as_bytes()) else {
        ui.label(RichText::new("Couldn't make the code.").color(MUTED));
        return;
    };
    let modules = code.width();
    let colors = code.to_colors();
    let quiet = 2usize;
    let cell = size / (modules + 2 * quiet) as f32;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, egui::CornerRadius::same(8), Color32::WHITE);
    for (index, color) in colors.iter().enumerate() {
        if *color != qrcode::Color::Dark {
            continue;
        }
        let (x, y) = (index % modules + quiet, index / modules + quiet);
        let min = rect.min + egui::vec2(x as f32 * cell, y as f32 * cell);
        // A hair over a cell, so no seams show between dark modules.
        painter.rect_filled(egui::Rect::from_min_size(min, egui::vec2(cell + 0.5, cell + 0.5)), 0.0, Color32::BLACK);
    }
}

pub fn show(app: &mut SettingsApp, ui: &mut egui::Ui) {
    header(
        ui,
        "Onyx Drop",
        "Send files between your iPhone and this PC over Wi-Fi, with the Shortcuts app already on your iPhone.",
    );
    card(ui, "Onyx Drop", |ui| {
        row(
            ui,
            "Onyx Drop",
            "Listens on your local network for your paired iPhone, and adds \u{201c}Send to iPhone\u{201d} to File Explorer's right-click menu.",
            |ui| {
                toggle(ui, &mut app.config.drop.enabled, "Onyx Drop");
            },
        );
    });
    if !app.config.drop.enabled {
        return;
    }
    let config_dir = app.config_file.parent().map(PathBuf::from).unwrap_or_default();

    ui.add_space(18.0);
    card(ui, "1. Add the shortcut to your iPhone", |ui| {
        if protocol::SHORTCUT_LINK.is_empty() {
            ui.label(
                RichText::new(
                    "The Onyx Drop shortcut's link isn't in this copy of Onyx yet. Build it once in the Shortcuts app (see docs/onyx-drop-shortcut.md), then it can be shared from here.",
                )
                .color(MUTED),
            );
        } else {
            ui.horizontal(|ui| {
                qr(ui, protocol::SHORTCUT_LINK, 168.0);
                ui.add_space(16.0);
                ui.vertical(|ui| {
                    ui.label("Scan this with your iPhone's camera, then tap Add Shortcut.");
                    ui.label(RichText::new("Do this once on each iPhone.").color(MUTED));
                });
            });
        }
    });

    ui.add_space(18.0);
    card(ui, "2. Pair your iPhone with this PC", |ui| {
        let key = protocol::load_or_create_key(&config_dir);
        match (local_address(), key) {
            (Some(address), Ok(key)) => {
                let url = protocol::pairing_url(address, &key);
                ui.horizontal(|ui| {
                    qr(ui, &url, 168.0);
                    ui.add_space(16.0);
                    ui.vertical(|ui| {
                        ui.label("The first time you use Onyx Drop, the shortcut asks you to scan this code.");
                        ui.label(RichText::new("Your iPhone and this PC need to be on the same Wi-Fi.").color(MUTED));
                        ui.label(
                            RichText::new("If Windows asks, allow Onyx on private networks.").color(MUTED),
                        );
                        ui.add_space(8.0);
                        ui.label(RichText::new(format!("This PC: {address}")).small().color(MUTED));
                        if ui
                            .button("New pairing code")
                            .on_hover_text("Unpairs every iPhone; each scans the new code.")
                            .clicked()
                        {
                            if let Err(error) = protocol::new_key(&config_dir) {
                                app.status = Some(format!("Couldn't make a new pairing code: {error}"));
                            }
                        }
                    });
                });
            }
            (None, _) => {
                ui.label(
                    RichText::new("This PC isn't on a network. Connect it to the same Wi-Fi as your iPhone.").color(MUTED),
                );
            }
            (_, Err(error)) => {
                ui.label(RichText::new(format!("Couldn't make a pairing code: {error}")).color(MUTED));
            }
        }
    });

    ui.add_space(18.0);
    card(ui, "How to use it", |ui| {
        for line in [
            "iPhone to PC: tap Share on photos or files, then Onyx Drop.",
            "PC to iPhone: right-click files, Show more options, Send to iPhone (Onyx Drop). Then run Onyx Drop on your iPhone (from the Shortcuts app or its Home Screen icon) to get them.",
            "Files wait for your iPhone for 15 minutes.",
        ] {
            ui.label(RichText::new(line).color(MUTED));
        }
        divider(ui);
        row(ui, "Received files", "Downloads \u{203a} Onyx Drop", |ui| {
            if ui.button("Open folder").clicked() {
                let folder = received_folder();
                let _ = std::fs::create_dir_all(&folder);
                let _ = std::process::Command::new("explorer.exe").arg(&folder).spawn();
            }
        });
    });
}
