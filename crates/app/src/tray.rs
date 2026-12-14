//! System tray icon (StatusNotifierItem over D-Bus via ksni).
//!
//! ksni is used instead of a GTK3 AppIndicator binding because GTK3 cannot be loaded
//! into a GTK4 process. KDE, Xfce, Cinnamon and others host it natively; GNOME Shell
//! needs the AppIndicator extension.

use gdrive_sync_core::status::OverallStatus;
use gdrive_sync_core::APP_ID;
use ksni::blocking::TrayMethods;
use ksni::menu::{MenuItem, StandardItem};

use crate::app::AppMsg;

pub struct TrayModel {
    pub status: OverallStatus,
    pub summary: String,
    pub all_paused: bool,
    pub tx: relm4::Sender<AppMsg>,
}

impl ksni::Tray for TrayModel {
    fn id(&self) -> String {
        APP_ID.into()
    }

    fn title(&self) -> String {
        "rclone Google Drive Sync".into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }

    fn status(&self) -> ksni::Status {
        match self.status {
            OverallStatus::Error => ksni::Status::NeedsAttention,
            _ => ksni::Status::Active,
        }
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        [22, 32, 48, 64]
            .iter()
            .map(|s| render_icon(self.status, *s))
            .collect()
    }

    fn attention_icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icon_pixmap()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "rclone Google Drive Sync".into(),
            description: self.summary.clone(),
            icon_name: String::new(),
            icon_pixmap: Vec::new(),
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.tx.emit(AppMsg::ShowWindow);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: "Open".into(),
                icon_name: "window-new-symbolic".into(),
                activate: Box::new(|t: &mut Self| t.tx.emit(AppMsg::ShowWindow)),
                ..Default::default()
            }
            .into(),
            if self.all_paused {
                StandardItem {
                    label: "Resume All".into(),
                    icon_name: "media-playback-start-symbolic".into(),
                    activate: Box::new(|t: &mut Self| t.tx.emit(AppMsg::ResumeAll)),
                    ..Default::default()
                }
                .into()
            } else {
                StandardItem {
                    label: "Pause All".into(),
                    icon_name: "media-playback-pause-symbolic".into(),
                    activate: Box::new(|t: &mut Self| t.tx.emit(AppMsg::PauseAll)),
                    ..Default::default()
                }
                .into()
            },
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit-symbolic".into(),
                activate: Box::new(|t: &mut Self| t.tx.emit(AppMsg::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

pub type TrayHandle = ksni::blocking::Handle<TrayModel>;

/// Start the tray. Fails when no StatusNotifierItem host is running.
pub fn spawn(tx: relm4::Sender<AppMsg>) -> Result<TrayHandle, String> {
    let model = TrayModel {
        status: OverallStatus::Empty,
        summary: "Starting...".into(),
        all_paused: false,
        tx,
    };
    model.spawn().map_err(|e| e.to_string())
}

fn status_color(status: OverallStatus) -> (u8, u8, u8) {
    match status {
        OverallStatus::Idle => (0x2e, 0xc2, 0x7e),    // green
        OverallStatus::Syncing => (0x35, 0x84, 0xe4), // blue
        OverallStatus::Error => (0xe0, 0x1b, 0x24),   // red
        OverallStatus::Paused => (0x9a, 0x99, 0x96),  // grey
        OverallStatus::Empty => (0x77, 0x76, 0x7b),
    }
}

/// Draw the tray icon: a colored disc with a white glyph per status
/// (ring = idle, arrows-ish double ring = syncing, "!" = error, "||" = paused).
pub fn render_icon(status: OverallStatus, size: i32) -> ksni::Icon {
    let (r, g, b) = status_color(status);
    let s = size as f32;
    let c = s / 2.0;
    let radius = s * 0.46;
    let mut data = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let d = ((px - c).powi(2) + (py - c).powi(2)).sqrt();
            let disc = (radius - d + 0.5).clamp(0.0, 1.0);
            let glyph = glyph_coverage(status, px / s, py / s, d / s);
            let alpha = disc;
            let mix = |base: u8| (base as f32 * (1.0 - glyph) + 255.0 * glyph).round() as u8;
            data.extend_from_slice(&[(alpha * 255.0) as u8, mix(r), mix(g), mix(b)]);
        }
    }
    ksni::Icon {
        width: size,
        height: size,
        data,
    }
}

/// Coverage (0..1) of the white glyph at normalized coordinates.
fn glyph_coverage(status: OverallStatus, u: f32, v: f32, dn: f32) -> f32 {
    let ring = |inner: f32, outer: f32| if dn >= inner && dn <= outer { 1.0 } else { 0.0 };
    let rect = |x0: f32, x1: f32, y0: f32, y1: f32| {
        if u >= x0 && u <= x1 && v >= y0 && v <= y1 {
            1.0
        } else {
            0.0
        }
    };
    match status {
        OverallStatus::Idle | OverallStatus::Empty => ring(0.16, 0.25),
        OverallStatus::Syncing => {
            // A ring with two gaps reads as "rotating arrows" at tray sizes.
            let on_ring = ring(0.17, 0.27);
            let gap = (u - 0.5).abs() < 0.07 && (v < 0.5);
            let gap2 = (u - 0.5).abs() < 0.07 && (v > 0.5);
            if gap || gap2 {
                0.0
            } else {
                on_ring
            }
        }
        OverallStatus::Error => {
            f32::max(rect(0.44, 0.56, 0.22, 0.60), rect(0.44, 0.56, 0.68, 0.80))
        }
        OverallStatus::Paused => {
            f32::max(rect(0.33, 0.44, 0.28, 0.72), rect(0.56, 0.67, 0.28, 0.72))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icons_have_argb_layout_and_status_colors() {
        let icon = render_icon(OverallStatus::Error, 32);
        assert_eq!(icon.data.len(), 32 * 32 * 4);
        // Corner is transparent, a point on the disc edge region is red.
        assert_eq!(icon.data[0], 0);
        let idx = ((16 * 32) + 4) * 4;
        assert_eq!(&icon.data[idx..idx + 4], &[255, 0xe0, 0x1b, 0x24]);
        let blue = render_icon(OverallStatus::Syncing, 32);
        assert_eq!(&blue.data[idx + 1..idx + 4], &[0x35, 0x84, 0xe4]);
    }
}
