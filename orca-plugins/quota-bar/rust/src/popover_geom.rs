use crate::model::ProviderTab;
#[derive(Debug, Copy, Clone, PartialEq, Default)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}
pub type CgRect = Rect;
pub type AppKitRect = Rect;
#[derive(Debug, Copy, Clone)]
pub struct Screen {
    pub frame: Rect,
    pub visible: Rect,
}
impl Rect {
    fn contains(self, (x, y): (f64, f64)) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }
    fn overlap(self, r: Rect) -> f64 {
        ((self.x + self.width).min(r.x + r.width) - self.x.max(r.x)).max(0.)
            * ((self.y + self.height).min(r.y + r.height) - self.y.max(r.y)).max(0.)
    }
}
pub fn cg_rect_to_appkit(mut cg: CgRect, main_screen_logical_height_pt: f64) -> AppKitRect {
    cg.y = main_screen_logical_height_pt - cg.y - cg.height;
    cg
}
pub fn compute_popover_frame(
    window: Option<Rect>,
    mouse: (f64, f64),
    tab: ProviderTab,
    screens: &[Screen],
    height: f64,
    width: f64,
) -> Rect {
    let (x, y, anchor) = if let Some(w) = window {
        if tab == ProviderTab::Session {
            let clicked = w.contains(mouse)
                && mouse.1 <= w.y + 32.
                && mouse.0 >= w.x + (w.width - 680.).max(0.);
            let x = if clicked {
                mouse.0 - width + 48.
            } else {
                (w.x + w.width - width - 96.).max(w.x + 10.)
            };
            (
                x,
                w.y + 32.,
                if clicked {
                    mouse
                } else {
                    (x + width, w.y + 12.)
                },
            )
        } else {
            let clicked = w.contains(mouse) && mouse.1 <= w.y + 32. && mouse.0 <= w.x + 680.;
            let slot = match tab {
                ProviderTab::Antigravity => 10.,
                ProviderTab::Models => 92.,
                ProviderTab::Codex => 176.,
                ProviderTab::Kiro => 248.,
                ProviderTab::OpenCode => 330.,
                ProviderTab::E2b => 396.,
                ProviderTab::Session => unreachable!(),
            };
            let x = if clicked { mouse.0 - 28. } else { w.x + slot };
            (x, w.y + 32., if clicked { mouse } else { (x, w.y + 12.) })
        }
    } else {
        let x = if tab == ProviderTab::Session {
            mouse.0 - width + 48.
        } else {
            mouse.0 - 28.
        };
        (x, mouse.1 + 12., mouse)
    };
    let Some(first) = screens.first() else {
        return Rect {
            x,
            y,
            width,
            height,
        };
    };
    let target = screens
        .iter()
        .find(|s| s.frame.contains(anchor))
        .or_else(|| {
            window.and_then(|w| {
                screens
                    .iter()
                    .filter(|s| s.frame.overlap(w) > 0.)
                    .max_by(|a, b| a.frame.overlap(w).total_cmp(&b.frame.overlap(w)))
            })
        })
        .unwrap_or(first)
        .visible;
    let height = height.clamp(1., target.height.max(1.));
    let width = width.min(target.width);
    Rect {
        x: x.clamp(target.x, target.x + (target.width - width).max(0.)),
        y: y.clamp(target.y, target.y + (target.height - height).max(0.)),
        width,
        height,
    }
}
