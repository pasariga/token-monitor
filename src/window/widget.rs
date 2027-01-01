use super::*;
use windows_sys::Win32::{Graphics::Dwm::*, UI::Controls::MARGINS};

const LEFT: i32 = 18;
const TAB_Y: i32 = 45;
const TAB_W: i32 = 80;
const TAB_H: i32 = 29;
const ROUNDING: i32 = 32;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub(super) enum Period {
    #[default]
    Today,
    Month,
    PreviousMonth,
    Lifetime,
}

impl Period {
    pub(super) const ALL: [Self; 4] = [
        Self::Today,
        Self::Month,
        Self::PreviousMonth,
        Self::Lifetime,
    ];
    pub(super) const LABELS: [&'static str; 4] = ["今日", "本月", "上月", "累计"];

    fn label(self) -> &'static str {
        Self::LABELS[self as usize]
    }

    fn scope_label(self, opencode: bool) -> &'static str {
        if opencode && self == Self::Lifetime {
            "保留合计"
        } else {
            self.label()
        }
    }

    fn opencode_value(self, snapshot: &Snapshot) -> Option<i64> {
        if self == Self::Lifetime {
            snapshot.opencode_retained_total
        } else {
            self.value(snapshot.opencode)
        }
    }

    fn value(self, usage: Usage) -> Option<i64> {
        match self {
            Self::Today => usage.today,
            Self::Month => usage.month,
            Self::PreviousMonth => usage.previous_month,
            Self::Lifetime => usage.lifetime,
        }
    }
}

pub(super) fn period_hit(mouse: POINT, dpi: u32) -> Option<Period> {
    if !(px(TAB_Y, dpi)..px(TAB_Y + TAB_H, dpi)).contains(&mouse.y) {
        return None;
    }
    Period::ALL.iter().enumerate().find_map(|(i, period)| {
        let left = LEFT + TAB_W * i as i32;
        (px(left, dpi)..px(left + TAB_W, dpi))
            .contains(&mouse.x)
            .then_some(*period)
    })
}

unsafe fn dwm<T>(hwnd: HWND, attribute: DWMWINDOWATTRIBUTE, value: &T) -> bool {
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            attribute as u32,
            (value as *const T).cast(),
            mem::size_of::<T>() as u32,
        ) >= 0
    }
}

pub(super) unsafe fn apply_visual(hwnd: HWND, state: &State) {
    unsafe {
        if state.widget.get().is_null() {
            return;
        }
        let (material, hide_taskbar, opacity, theme) = {
            let settings = state.settings.borrow();
            (
                settings.material,
                settings.hide_taskbar,
                settings.opacity.clamp(82, 100),
                settings.theme,
            )
        };
        let dark = match theme {
            Theme::Light => false,
            Theme::Dark => true,
            Theme::System => system_dark(),
        };
        let previous = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let frame_style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let frame_bits = WS_THICKFRAME | WS_SYSMENU;
        let task_style = if hide_taskbar {
            WS_EX_TOOLWINDOW
        } else {
            WS_EX_APPWINDOW
        };
        let taskbar_changed = (previous & (WS_EX_TOOLWINDOW | WS_EX_APPWINDOW)) != task_style;
        let visible = IsWindowVisible(hwnd) != 0;
        if taskbar_changed && visible {
            ShowWindow(hwnd, SW_HIDE);
        }
        let wanted = match material {
            Material::Tint => DWMSBT_NONE,
            Material::Acrylic => DWMSBT_TRANSIENTWINDOW,
            Material::Mica => DWMSBT_MAINWINDOW,
        };
        let transparent_effects = transparency_enabled();
        let old_glass = state.glass.get();
        let mut glass = wanted != DWMSBT_NONE && transparent_effects;
        let desired_style = |glass: bool| {
            (previous & !(WS_EX_APPWINDOW | WS_EX_TOOLWINDOW | WS_EX_LAYERED))
                | task_style
                | if !glass && opacity != 100 {
                    WS_EX_LAYERED
                } else {
                    0
                }
        };
        let mut style = desired_style(glass);
        if previous != style {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style as isize);
        }
        if glass {
            if frame_style & frame_bits != frame_bits {
                SetWindowLongPtrW(hwnd, GWL_STYLE, (frame_style | frame_bits) as isize);
            }
        }
        dwm(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &i32::from(dark));
        dwm(hwnd, DWMWA_BORDER_COLOR, &0xfffffffeu32);
        dwm(hwnd, DWMWA_TRANSITIONS_FORCEDISABLED, &1i32);
        if glass {
            SetWindowRgn(hwnd, null_mut(), 0);
            dwm(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_ROUND);
            let frame = MARGINS {
                cxLeftWidth: -1,
                cxRightWidth: -1,
                cyTopHeight: -1,
                cyBottomHeight: -1,
            };
            glass = dwm(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &wanted)
                && DwmExtendFrameIntoClientArea(hwnd, &frame) >= 0;
        }
        if !glass {
            if frame_style & frame_bits != 0 {
                SetWindowLongPtrW(hwnd, GWL_STYLE, (frame_style & !frame_bits) as isize);
            }
            if wanted != DWMSBT_NONE || old_glass {
                dwm(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &DWMSBT_NONE);
                let frame = mem::zeroed::<MARGINS>();
                DwmExtendFrameIntoClientArea(hwnd, &frame);
            }
            dwm(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &DWMWCP_DONOTROUND);
            if style != desired_style(false) {
                style = desired_style(false);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style as isize);
            }
            let dpi = state.dpi.get();
            let r = px(ROUNDING, dpi);
            let region = CreateRoundRectRgn(0, 0, px(WIDTH, dpi), px(HEIGHT, dpi), r, r);
            if !region.is_null() && SetWindowRgn(hwnd, region, 0) == 0 {
                DeleteObject(region);
            }
            if style & WS_EX_LAYERED != 0 {
                SetLayeredWindowAttributes(
                    hwnd,
                    0,
                    ((u16::from(opacity) * 255 + 50) / 100) as u8,
                    LWA_ALPHA,
                );
            }
        }
        state.glass.set(glass);
        if previous != style || old_glass != glass || (frame_style & frame_bits != 0) != glass {
            SetWindowPos(
                hwnd,
                null_mut(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
        if taskbar_changed && visible {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }
}

fn transparency_enabled() -> bool {
    unsafe {
        let mut value = 1u32;
        let mut bytes = 4;
        let status = RegGetValueW(
            HKEY_CURRENT_USER,
            wide(SYSTEM_THEME).as_ptr(),
            wide("EnableTransparency").as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut value as *mut u32).cast(),
            &mut bytes,
        );
        status != ERROR_SUCCESS || value != 0
    }
}

const fn rgb(r: u32, g: u32, b: u32) -> u32 {
    r | (g << 8) | (b << 16)
}

struct Palette {
    bg: u32,
    stroke: u32,
    text: u32,
    secondary: u32,
    subdued: u32,
    surface: u32,
    selected: u32,
    emphasis: u32,
    codex: u32,
    agy: u32,
    track: u32,
}

impl Palette {
    fn new(dark: bool) -> Self {
        if dark {
            Self {
                bg: rgb(25, 30, 43),
                stroke: rgb(51, 61, 80),
                text: rgb(239, 243, 250),
                secondary: rgb(189, 201, 220),
                subdued: rgb(158, 174, 198),
                surface: rgb(36, 43, 60),
                selected: rgb(56, 69, 95),
                emphasis: rgb(198, 218, 251),
                codex: rgb(136, 166, 227),
                agy: rgb(114, 188, 176),
                track: rgb(48, 59, 77),
            }
        } else {
            Self {
                bg: rgb(237, 242, 251),
                stroke: rgb(196, 209, 229),
                text: rgb(25, 37, 59),
                secondary: rgb(49, 67, 97),
                subdued: rgb(77, 96, 126),
                surface: rgb(224, 232, 245),
                selected: rgb(198, 218, 247),
                emphasis: rgb(32, 62, 114),
                codex: rgb(73, 112, 180),
                agy: rgb(37, 132, 121),
                track: rgb(194, 209, 231),
            }
        }
    }
}

pub(super) unsafe fn make_font(height: i32, weight: i32, quality: u8) -> HFONT {
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET.into(),
            OUT_DEFAULT_PRECIS.into(),
            CLIP_DEFAULT_PRECIS.into(),
            quality.into(),
            DEFAULT_PITCH.into(),
            wide("Microsoft YaHei UI").as_ptr(),
        )
    }
}

struct Canvas {
    dc: HDC,
    dpi: u32,
    glass: bool,
}

impl Canvas {
    fn rect(&self, (x, y, w, h): (i32, i32, i32, i32)) -> RECT {
        let p = |v| px(v, self.dpi);
        RECT {
            left: p(x),
            top: p(y),
            right: p(x + w),
            bottom: p(y + h),
        }
    }

    unsafe fn block(&self, bounds: (i32, i32, i32, i32), radius: i32, color: u32) {
        unsafe {
            if bounds.2 <= 0 || bounds.3 <= 0 {
                return;
            }
            let rect = self.rect(bounds);
            let brush = CreateSolidBrush(color);
            if radius == 0 {
                FillRect(self.dc, &rect, brush);
            } else {
                let fill = SelectObject(self.dc, brush);
                let pen = SelectObject(self.dc, GetStockObject(NULL_PEN));
                let diameter = px(radius * 2, self.dpi);
                RoundRect(
                    self.dc,
                    rect.left,
                    rect.top,
                    rect.right,
                    rect.bottom,
                    diameter,
                    diameter,
                );
                SelectObject(self.dc, pen);
                SelectObject(self.dc, fill);
            }
            DeleteObject(brush);
        }
    }

    unsafe fn outline(&self, color: u32) {
        unsafe {
            let rect = self.rect((0, 0, WIDTH, HEIGHT));
            let pen = CreatePen(PS_SOLID, 1, color);
            let old_pen = SelectObject(self.dc, pen);
            let brush = SelectObject(self.dc, GetStockObject(NULL_BRUSH));
            let diameter = px(ROUNDING, self.dpi);
            RoundRect(
                self.dc,
                rect.left,
                rect.top,
                rect.right,
                rect.bottom,
                diameter,
                diameter,
            );
            SelectObject(self.dc, brush);
            SelectObject(self.dc, old_pen);
            DeleteObject(pen);
        }
    }

    unsafe fn text(
        &self,
        text: &str,
        bounds: (i32, i32, i32, i32),
        size: i32,
        weight: i32,
        color: u32,
        alignment: u32,
    ) {
        unsafe {
            let quality = if self.glass {
                ANTIALIASED_QUALITY
            } else {
                CLEARTYPE_QUALITY
            };
            let size = px(size, self.dpi);
            let mut font = make_font(size, weight, quality);
            let old = SelectObject(self.dc, font);
            let value = wide(text);
            let length = value.len() as i32 - 1;
            let mut rect = self.rect(bounds);
            let mut extent = SIZE { cx: 0, cy: 0 };
            let available = rect.right - rect.left;
            if GetTextExtentPoint32W(self.dc, value.as_ptr(), length, &mut extent) != 0
                && extent.cx > available
            {
                let smaller =
                    make_font((size * (available - 2) / extent.cx).max(1), weight, quality);
                if !smaller.is_null() {
                    SelectObject(self.dc, smaller);
                    DeleteObject(font);
                    font = smaller;
                }
            }
            SetTextColor(self.dc, color);
            DrawTextW(
                self.dc,
                value.as_ptr(),
                length,
                &mut rect,
                DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX | alignment,
            );
            SelectObject(self.dc, old);
            DeleteObject(font);
        }
    }
}

fn group(value: i64) -> String {
    let digits = value.to_string();
    let mut result = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index != 0 && (digits.len() - index).is_multiple_of(3) {
            result.push(',');
        }
        result.push(digit);
    }
    result
}

fn number(value: Option<i64>, full: bool) -> String {
    let Some(value) = value else {
        return "—".into();
    };
    if full || value < 1_000 {
        return group(value);
    }
    let digits = i128::from(value);
    for (unit, suffix, scale) in [
        (1_000i128, "K", 10i128),
        (1_000_000, "M", 10),
        (1_000_000_000, "B", 100),
    ] {
        let rounded = (digits * scale + unit / 2) / unit;
        if rounded >= scale * 1000 && suffix != "B" {
            continue;
        }
        if digits < unit && rounded < scale {
            continue;
        }
        let whole = rounded / scale;
        let fractional = rounded % scale;
        if fractional == 0 {
            return format!("{whole}{suffix}");
        }
        let fractional = if scale == 100 {
            format!("{fractional:02}")
        } else {
            fractional.to_string()
        };
        return format!("{whole}.{}{suffix}", fractional.trim_end_matches('0'));
    }
    group(value)
}

fn opencode_status(snapshot: &Snapshot, configured: bool) -> &'static str {
    if !configured {
        "未配置 TOKEN_MONITOR_OPENCODE_DB（绝对路径）"
    } else if snapshot.opencode_retained_total.is_none() {
        "部分数据 · 当前无可用记录"
    } else {
        "部分数据 · 非完整历史"
    }
}

pub(super) unsafe fn paint(hwnd: HWND, state: &State) {
    unsafe {
        let mut ps = mem::zeroed::<PAINTSTRUCT>();
        let dc = BeginPaint(hwnd, &mut ps);
        if dc.is_null() {
            return;
        }
        let dpi = state.dpi.get();
        let width = px(WIDTH, dpi);
        let height = px(HEIGHT, dpi);
        let buffer = CreateCompatibleDC(dc);
        let bitmap = CreateCompatibleBitmap(dc, width, height);
        let old = if buffer.is_null() || bitmap.is_null() {
            null_mut()
        } else {
            SelectObject(buffer, bitmap)
        };
        let target = if old.is_null() { dc } else { buffer };
        SetBkMode(target, TRANSPARENT as i32);
        let prefs = state.settings.borrow();
        let data = state.screen.borrow();
        let is_dark = match prefs.theme {
            Theme::Dark => true,
            Theme::Light => false,
            Theme::System => system_dark(),
        };
        let glass = state.glass.get();
        let canvas = Canvas {
            dc: target,
            dpi,
            glass,
        };
        let p = Palette::new(is_dark);
        canvas.block((0, 0, WIDTH, HEIGHT), 0, if glass { 0 } else { p.bg });
        if !glass {
            canvas.outline(p.stroke);
        }

        canvas.block((LEFT, 24, 6, 6), 3, p.codex);
        canvas.text(
            if prefs.opencode_scope {
                "Token Monitor · OpenCode"
            } else {
                "Token Monitor"
            },
            (31, 11, 233, 28),
            15,
            600,
            p.text,
            DT_LEFT,
        );
        canvas.text(
            "⚙",
            (WIDTH - 80, 11, 32, 28),
            16,
            400,
            p.secondary,
            DT_CENTER,
        );
        canvas.text(
            "×",
            (WIDTH - 45, 11, 29, 28),
            18,
            400,
            p.secondary,
            DT_CENTER,
        );

        canvas.block((LEFT, TAB_Y, TAB_W * 4, TAB_H), 10, p.surface);
        for (i, period) in Period::ALL.into_iter().enumerate() {
            let x = LEFT + TAB_W * i as i32;
            let active = period == prefs.period;
            if active {
                canvas.block((x + 2, TAB_Y + 2, TAB_W - 4, TAB_H - 4), 8, p.selected);
            }
            canvas.text(
                period.scope_label(prefs.opencode_scope),
                (x, TAB_Y, TAB_W, TAB_H),
                12,
                if active { 600 } else { 400 },
                if active { p.emphasis } else { p.subdued },
                DT_CENTER,
            );
        }

        let period = prefs.period;
        let secondary = if period == Period::Today {
            Period::Month
        } else {
            Period::Today
        };
        let full = prefs.full_numbers ^ state.full_override.get();
        let right = WIDTH - LEFT;
        if prefs.opencode_scope {
            let snapshot = &data.data;
            canvas.text(
                "OpenCode · 仅保留数据",
                (LEFT, 85, 196, 19),
                12,
                600,
                p.secondary,
                DT_LEFT,
            );
            canvas.text(
                &number(period.opencode_value(snapshot), full),
                (LEFT, 104, 205, 49),
                36,
                700,
                p.text,
                DT_LEFT,
            );
            canvas.text(
                secondary.scope_label(true),
                (247, 85, right - 247, 19),
                12,
                400,
                p.subdued,
                DT_RIGHT,
            );
            canvas.text(
                &number(secondary.opencode_value(snapshot), full),
                (229, 110, right - 229, 32),
                19,
                600,
                p.secondary,
                DT_RIGHT,
            );
            let status = opencode_status(snapshot, state.opencode_configured);
            canvas.text(
                status,
                (LEFT, 155, right - LEFT, 22),
                14,
                600,
                p.text,
                DT_LEFT,
            );
            canvas.text(
                "不计入原四源总数；不应用四源模型筛选",
                (LEFT, 185, right - LEFT, 22),
                12,
                400,
                p.secondary,
                DT_LEFT,
            );
            canvas.text(
                "删除或回退记录后，保留合计可能减少",
                (LEFT, 211, right - LEFT, 22),
                12,
                400,
                p.subdued,
                DT_LEFT,
            );
        } else {
            let all = [
                data.data.codex,
                data.data.antigravity,
                data.data.claude,
                data.data.gemini,
            ];
            let selected = if let Some(model) = &prefs.model {
                let model_usage = data.data.models.get(model).copied().unwrap_or_default();
                std::array::from_fn(|i| {
                    if model_usage[i].events > 0 {
                        model_usage[i]
                    } else if all[i].coverage != Coverage::Unavailable {
                        Usage {
                            today: Some(0),
                            month: Some(0),
                            previous_month: Some(0),
                            lifetime: Some(0),
                            coverage: all[i].coverage,
                            ..Usage::default()
                        }
                    } else {
                        Usage::default()
                    }
                })
            } else {
                all
            };
            let rows: Vec<_> = ["Codex", "Antigravity", "Claude Code", "Gemini CLI"]
                .into_iter()
                .zip(selected)
                .zip([p.codex, p.agy, rgb(193, 137, 104), rgb(134, 167, 235)])
                .enumerate()
                .filter_map(|(i, ((name, usage), color))| {
                    prefs.clients_visible[i].then_some((name, usage, color))
                })
                .collect();
            let sum = |range: Period| {
                rows.iter()
                    .filter_map(|(_, usage, _)| range.value(*usage))
                    .reduce(i64::saturating_add)
            };
            let total = sum(period);
            let other = sum(secondary);
            canvas.text(
                prefs.model.as_deref().map_or("总 Token", |model| {
                    if model.is_empty() {
                        "未知模型"
                    } else {
                        model
                    }
                }),
                (LEFT, 85, 196, 19),
                12,
                400,
                p.secondary,
                DT_LEFT,
            );
            canvas.text(
                &number(total, full),
                (LEFT, 104, 205, 49),
                36,
                700,
                p.text,
                DT_LEFT,
            );
            canvas.text(
                secondary.label(),
                (247, 85, right - 247, 19),
                12,
                400,
                p.subdued,
                DT_RIGHT,
            );
            canvas.text(
                &number(other, full),
                (229, 110, right - 229, 32),
                19,
                600,
                p.secondary,
                DT_RIGHT,
            );

            let step = if rows.len() <= 2 { 32 } else { 22 };
            for (i, &(name, usage, color)) in rows.iter().enumerate() {
                let y = 151 + i as i32 * step;
                canvas.block((LEFT, y + 8, 7, 7), 3, color);
                canvas.text(name, (LEFT + 14, y, 124, 23), 14, 600, p.text, DT_LEFT);
                if usage.coverage != Coverage::Available {
                    let label = if usage.coverage == Coverage::Partial {
                        "部分"
                    } else {
                        "无数据"
                    };
                    canvas.text(label, (143, y, 68, 23), 10, 400, p.subdued, DT_LEFT);
                }
                canvas.text(
                    &number(period.value(usage), full),
                    (214, y, right - 214, 23),
                    16,
                    600,
                    p.text,
                    DT_RIGHT,
                );
            }
            let length = TAB_W * 4;
            canvas.block((LEFT, 241, length, 4), 2, p.track);
            if let Some(total) = total.filter(|total| *total > 0) {
                let mut consumed: i128 = 0;
                let mut offset = 0;
                for (_, usage, color) in rows {
                    consumed += i128::from(period.value(usage).unwrap_or_default());
                    let end = (i128::from(length) * consumed / i128::from(total))
                        .clamp(0, i128::from(length)) as i32;
                    if end > offset {
                        canvas.block((LEFT + offset, 241, end - offset, 4), 2, color);
                    }
                    offset = end;
                }
            }
        }
        let footer = match data.status {
            Status::Importing => "正在读取本机历史".into(),
            Status::Updated => format!("更新于 {}", data.updated),
            Status::Manual => "已暂停统计".into(),
            Status::Low => "内存不足 2 GiB · 已暂停".into(),
            Status::Error => "统计读取失败 · 将重试".into(),
        };
        canvas.text(&footer, (LEFT, 249, 201, 20), 11, 400, p.subdued, DT_LEFT);
        canvas.text(
            if full {
                "点击数值缩写"
            } else {
                "点击查看完整值"
            },
            (220, 249, right - 220, 20),
            11,
            400,
            p.subdued,
            DT_RIGHT,
        );
        if !old.is_null() {
            BitBlt(dc, 0, 0, width, height, buffer, 0, 0, SRCCOPY);
            SelectObject(buffer, old);
        }
        if !bitmap.is_null() {
            DeleteObject(bitmap);
        }
        if !buffer.is_null() {
            DeleteDC(buffer);
        }
        EndPaint(hwnd, &ps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_numbers_round_and_promote_at_units() {
        for (value, wanted) in [
            (0, "0"),
            (999, "999"),
            (12_530, "12.5K"),
            (131_074_391, "131.1M"),
            (1_215_021_300, "1.22B"),
            (999_950, "1M"),
            (999_950_000, "1B"),
            (1_000_000_000, "1B"),
            (1_203_000_000, "1.2B"),
        ] {
            assert_eq!(number(Some(value), false), wanted);
        }
        assert_eq!(number(Some(1_215_021_300), true), "1,215,021,300");
        assert_eq!(number(None, true), "—");
    }
}

#[cfg(test)]
mod opencode_scope_tests {
    use super::*;

    #[test]
    fn status_distinguishes_explicit_config_and_unknown_count() {
        let mut snapshot = Snapshot::default();
        assert_eq!(
            opencode_status(&snapshot, false),
            "未配置 TOKEN_MONITOR_OPENCODE_DB（绝对路径）"
        );
        assert_eq!(
            opencode_status(&snapshot, true),
            "部分数据 · 当前无可用记录"
        );
        snapshot.opencode_retained_total = Some(10);
        assert_eq!(opencode_status(&snapshot, true), "部分数据 · 非完整历史");
    }

    #[test]
    fn retained_scope_never_reads_lifetime_as_historical_usage() {
        let snapshot = Snapshot {
            opencode: Usage {
                today: Some(10),
                month: Some(20),
                previous_month: None,
                lifetime: None,
                coverage: Coverage::Partial,
                events: 2,
            },
            opencode_retained_total: Some(30),
            ..Snapshot::default()
        };
        assert_eq!(Period::Today.opencode_value(&snapshot), Some(10));
        assert_eq!(Period::Lifetime.opencode_value(&snapshot), Some(30));
        assert_eq!(Period::Lifetime.value(snapshot.opencode), None);
        assert_eq!(Period::Lifetime.scope_label(true), "保留合计");
        assert_eq!(Period::Lifetime.scope_label(false), "累计");
    }
}
