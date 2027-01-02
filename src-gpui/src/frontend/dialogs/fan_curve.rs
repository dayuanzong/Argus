//! GPU-to-motherboard fan curve binding & interactive curve editor dialog.

use super::super::*;
use super::Modal;
use argus_core::fan_curve::{
    CURVE_MAX_TEMP, CURVE_MIN_TEMP, FanCurvePoint, FanCurveTempSource, FanTestTarget,
    GPU_FAN_CURVES_PREF, GpuFanCurves, GpuFanProfile, MAX_BOARD_FAN_CHANNELS, TEST_IDENTIFY_SECS,
    default_v100_points, evaluate_curve, gpu_effective_temp, gpu_fan_key, normalize_points,
};
use gpui_kit::component::dialog::Dialog;
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};
use widgets::{ButtonExt, Tone};

const PLOT_HEIGHT: f32 = 230.;
const PLOT_PAD_LEFT: f32 = 46.;
const PLOT_PAD_RIGHT: f32 = 16.;
const PLOT_PAD_TOP: f32 = 16.;
const PLOT_PAD_BOTTOM: f32 = 28.;
const MAX_CURVE_POINTS: usize = 8;

#[derive(Clone, Debug, PartialEq)]
pub(in crate::frontend) struct ActiveTestBadge {
    pub target: FanTestTarget,
    pub duty: f32,
    pub at: Instant,
}

/// Draft editing state for the open GPU fan curve modal.
#[derive(Clone, Debug)]
pub(in crate::frontend) struct GpuFanCurveDraft {
    pub gpu_key: String,
    pub gpu_name: String,
    pub profile: GpuFanProfile,
    pub selected_point: usize,
    pub dragging_point: Option<usize>,
    pub chart_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub active_test: Option<ActiveTestBadge>,
}

impl GpuFanCurveDraft {
    fn select_clamped(&mut self) {
        if self.profile.points.is_empty() {
            self.selected_point = 0;
        } else {
            self.selected_point = self.selected_point.min(self.profile.points.len() - 1);
        }
    }
}

fn plot_area(outer: Bounds<Pixels>) -> (f32, f32, f32, f32) {
    let x0 = f32::from(outer.left()) + PLOT_PAD_LEFT;
    let y0 = f32::from(outer.top()) + PLOT_PAD_TOP;
    let w = (f32::from(outer.size.width) - PLOT_PAD_LEFT - PLOT_PAD_RIGHT).max(40.);
    let h = (f32::from(outer.size.height) - PLOT_PAD_TOP - PLOT_PAD_BOTTOM).max(40.);
    (x0, y0, w, h)
}

fn temp_to_x(temp: f32, x0: f32, w: f32) -> f32 {
    let ratio = ((temp - CURVE_MIN_TEMP) / (CURVE_MAX_TEMP - CURVE_MIN_TEMP)).clamp(0., 1.);
    x0 + ratio * w
}

fn duty_to_y(duty: f32, y0: f32, h: f32) -> f32 {
    let ratio = (duty / 100.).clamp(0., 1.);
    y0 + (1. - ratio) * h
}

fn screen_to_curve(outer: Bounds<Pixels>, pos: Point<Pixels>) -> (f32, f32) {
    let (x0, y0, w, h) = plot_area(outer);
    let rx = ((f32::from(pos.x) - x0) / w).clamp(0., 1.);
    let ry = (1. - (f32::from(pos.y) - y0) / h).clamp(0., 1.);
    let temp = (CURVE_MIN_TEMP + rx * (CURVE_MAX_TEMP - CURVE_MIN_TEMP)).round();
    let duty = (ry * 100.).round().clamp(0., 100.);
    (temp, duty)
}

impl Desktop {
    pub(super) fn init_gpu_fan_curve(&mut self, args: &Value) {
        let gpu_key = text(args, "gpuKey").to_owned();
        let gpu_name = text(args, "gpuName").to_owned();
        let curves: GpuFanCurves = self.prefs.get(GPU_FAN_CURVES_PREF, Default::default());
        let profile = curves.profile_or_default(&gpu_key);
        self.overlay.gpu_fan_curve = Some(GpuFanCurveDraft {
            gpu_key,
            gpu_name,
            profile,
            selected_point: 0,
            dragging_point: None,
            chart_bounds: Rc::new(Cell::new(None)),
            active_test: None,
        });
    }

    pub(in crate::frontend) fn save_gpu_fan_curve(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(draft) = self.overlay.gpu_fan_curve.clone() else {
            return;
        };
        let mut curves: GpuFanCurves = self.prefs.get(GPU_FAN_CURVES_PREF, Default::default());
        curves.set_profile(draft.gpu_key, draft.profile);
        let value = serde_json::to_value(&curves).unwrap_or(Value::Null);
        self.preference(GPU_FAN_CURVES_PREF, value, window, cx);
        self.close_overlay(window, cx);
    }

    pub(in crate::frontend) fn reset_gpu_fan_curve(&mut self, cx: &mut Context<Self>) {
        if let Some(draft) = &mut self.overlay.gpu_fan_curve {
            draft.profile = argus_core::fan_curve::default_profile();
            draft.selected_point = 0;
            draft.dragging_point = None;
            cx.notify();
        }
    }

    pub(super) fn fan_curve_dialog(
        &mut self,
        dialog: Dialog,
        modal: &Modal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Dialog {
        let id = modal.id;
        let Some(draft) = self.overlay.gpu_fan_curve.clone() else {
            return dialog;
        };
        let p = self.nav.palette;
        let curves: GpuFanCurves = self.prefs.get(GPU_FAN_CURVES_PREF, Default::default());

        // Live hardware telemetry for this GPU and motherboard Super I/O fans.
        let snapshot = self.snapshot.as_deref();
        let live_gpu = snapshot.and_then(|s| {
            s.hardware
                .gpus
                .iter()
                .find(|g| gpu_fan_key(&g.info) == draft.gpu_key)
        });
        let live_core = live_gpu.and_then(|g| g.temperature);
        let live_mem = live_gpu.and_then(|g| g.details.as_deref().and_then(|d| d.memory_c));
        let driving_temp = live_gpu.and_then(|g| gpu_effective_temp(g, draft.profile.temp_source));
        let target_duty = driving_temp.map(|t| evaluate_curve(&draft.profile.points, t));

        let mut board_rpms: HashMap<u8, f32> = HashMap::new();
        let board_sensor_name = snapshot
            .and_then(|s| s.hardware.cpu_sensors.as_ref())
            .and_then(|cs| cs.board_sensor.as_deref());
        if let Some(fans) = snapshot
            .and_then(|s| s.hardware.cpu_sensors.as_ref())
            .map(|cs| &cs.board_fans)
        {
            for fan in fans {
                board_rpms.insert(fan.channel, fan.rpm);
            }
        }

        // Identify channels and GPU coolers actively claimed by other GPUs.
        let mut other_owners: HashMap<u8, String> = HashMap::new();
        let mut other_gpu_owners: HashMap<String, String> = HashMap::new();
        for (other_key, other_profile) in &curves.profiles {
            if other_key == &draft.gpu_key || !other_profile.enabled {
                continue;
            }
            let owner_name = snapshot
                .and_then(|s| {
                    s.hardware
                        .gpus
                        .iter()
                        .find(|g| gpu_fan_key(&g.info) == *other_key)
                        .map(|g| g.info.name.clone())
                })
                .unwrap_or_else(|| other_key.clone());
            for &ch in &other_profile.channels {
                other_owners.entry(ch).or_insert(owner_name.clone());
            }
            for gk in &other_profile.gpu_fans {
                other_gpu_owners.entry(gk.clone()).or_insert(owner_name.clone());
            }
        }

        let live_summary = match (driving_temp, target_duty) {
            (Some(t), Some(d)) => match (live_core, live_mem) {
                (Some(c), Some(m)) => {
                    format!("核心 {c:.0}°C · 显存 {m:.0}°C -> 目标转速 {d:.0}% (驱动 {t:.0}°C)")
                }
                _ => format!("当前温度 {t:.0}°C -> 目标转速 {d:.0}%"),
            },
            _ => "当前未读到 GPU 温度（启用接管且失去读数时将采用 75% 安全兜底转速）".to_owned(),
        };

        let header = div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(12.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(self.dialog_title(format!("风扇曲线 · {}", draft.gpu_name)))
                    .child(
                        div()
                            .mt(px(2.))
                            .text_color(p.muted)
                            .text_size(theme::font(12.))
                            .truncate()
                            .child(format!("硬件标识: {}（PCIe 换槽不串卡）", draft.gpu_key)),
                    ),
            )
            .child(
                div()
                    .px(px(10.))
                    .py(px(4.))
                    .rounded(px(6.))
                    .bg(p.layer)
                    .border_1()
                    .border_color(p.stroke)
                    .text_size(theme::font(12.))
                    .text_color(if draft.profile.enabled {
                        p.accent
                    } else {
                        p.ink
                    })
                    .child(live_summary),
            );

        let kernel_ready = self.kernel_sensors_supported() && self.held.settings.kernel_sensors;
        let kernel_warning = (!kernel_ready).then(|| {
            div()
                .px(px(12.))
                .py(px(8.))
                .rounded(px(6.))
                .bg(p.danger.opacity(0.12))
                .border_1()
                .border_color(p.danger.opacity(0.45))
                .text_size(theme::font(12.))
                .text_color(p.ink)
                .child("未开启「内核级传感器」：请先在 设置 -> 传感器 中启用管理员硬件监控，方可读取并控制主板风扇。")
        });

        let takeover_card = div()
            .p(px(12.))
            .rounded(px(8.))
            .bg(p.layer)
            .border_1()
            .border_color(p.stroke)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(16.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(self.toggle(
                        "fan-curve-enable-toggle",
                        "启用接管主板风扇",
                        draft.profile.enabled,
                        false,
                        |this, on, _window, cx| {
                            if let Some(d) = &mut this.overlay.gpu_fan_curve {
                                d.profile.enabled = on;
                                cx.notify();
                            }
                        },
                        window,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(div().text_color(p.ink).child("启用 Argus 接管已选风扇"))
                            .child(
                                div()
                                    .text_size(theme::font(11.5))
                                    .text_color(p.muted)
                                    .child("关闭或退出后自动恢复主板 BIOS SmartFan 温控"),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(theme::font(12.))
                            .text_color(p.muted)
                            .child("测温源:"),
                    )
                    .child(
                        self.btn_small(
                            "fan-src-core",
                            "GPU 核心",
                            None,
                            if draft.profile.temp_source == FanCurveTempSource::Core {
                                Tone::Accent
                            } else {
                                Tone::Plain
                            },
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(d) = &mut this.overlay.gpu_fan_curve {
                                d.profile.temp_source = FanCurveTempSource::Core;
                                cx.notify();
                            }
                        })),
                    )
                    .child(
                        self.btn_small(
                            "fan-src-mem",
                            "核心 / 显存最高温",
                            None,
                            if draft.profile.temp_source == FanCurveTempSource::CoreOrMemory {
                                Tone::Accent
                            } else {
                                Tone::Plain
                            },
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(d) = &mut this.overlay.gpu_fan_curve {
                                d.profile.temp_source = FanCurveTempSource::CoreOrMemory;
                                cx.notify();
                            }
                        })),
                    ),
            );

        let now = Instant::now();
        let test_ttl = Duration::from_secs(TEST_IDENTIFY_SECS);
        let board_label = board_sensor_name.unwrap_or("NCT6798D");
        let active_test = draft
            .active_test
            .as_ref()
            .filter(|t| now.saturating_duration_since(t.at) < test_ttl);

        let mut channel_rows = Vec::new();
        for ch in 0..MAX_BOARD_FAN_CHANNELS {
            let bound = draft.profile.channels.contains(&ch);
            let rpm_text = match board_rpms.get(&ch) {
                Some(&rpm) if rpm > 0. => format!("{rpm:.0} RPM"),
                _ => "停转 / 未接".to_owned(),
            };
            let active_duty = active_test.and_then(|t| {
                (t.target == FanTestTarget::Board(ch)).then_some(t.duty)
            });
            let shared_note = other_owners.get(&ch).cloned();
            let display_idx = ch + 1;

            let check_dot = div()
                .size(px(16.))
                .rounded(px(4.))
                .border_1()
                .border_color(if bound { p.accent } else { p.stroke_strong })
                .bg(if bound { p.accent } else { p.control_face })
                .flex()
                .items_center()
                .justify_center()
                .text_size(theme::font(11.))
                .text_color(p.on_accent)
                .when(bound, |d| d.child("✓"));

            let row = div()
                .id(SharedString::from(format!("fan-ch-row-{ch}")))
                .px(px(10.))
                .py(px(7.))
                .rounded(px(6.))
                .border_1()
                .border_color(if bound { p.accent.opacity(0.6) } else { p.stroke })
                .bg(if bound {
                    p.accent.opacity(0.08)
                } else {
                    p.layer
                })
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .id(SharedString::from(format!("fan-ch-pick-{ch}")))
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(d) = &mut this.overlay.gpu_fan_curve {
                                if let Some(pos) = d.profile.channels.iter().position(|&c| c == ch)
                                {
                                    d.profile.channels.remove(pos);
                                } else {
                                    d.profile.channels.push(ch);
                                    d.profile.channels.sort_unstable();
                                }
                                cx.notify();
                            }
                        }))
                        .child(check_dot)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .text_color(p.ink)
                                                .truncate()
                                                .child(format!("{board_label} #{display_idx}")),
                                        )
                                        .child(
                                            div()
                                                .text_size(theme::font(11.))
                                                .text_color(p.muted)
                                                .child(format!("(fan.{ch})")),
                                        ),
                                )
                                .when_some(shared_note, |d, owner| {
                                    d.child(
                                        div()
                                            .text_size(theme::font(11.))
                                            .text_color(p.temperature)
                                            .truncate()
                                            .child(format!("同时绑定 {owner}（取更高转速）")),
                                    )
                                }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(theme::font(12.))
                                .text_color(if board_rpms.get(&ch).is_some_and(|r| *r > 0.) {
                                    p.ink
                                } else {
                                    p.muted
                                })
                                .child(rpm_text),
                        )
                        .child(self.identify_test_buttons(
                            &format!("fan-ch-{ch}"),
                            active_duty,
                            !kernel_ready,
                            move |this, duty, window, cx| {
                                this.toggle_identify_test(
                                    FanTestTarget::Board(ch),
                                    duty,
                                    window,
                                    cx,
                                );
                            },
                            cx,
                        )),
                );
            channel_rows.push(row);
        }

        // Enumerate GPUs that expose built-in GPU cooler fans (e.g. RTX 2080 Ti).
        let mut builtin_gpu_list: Vec<_> = snapshot
            .map(|s| {
                s.hardware
                    .gpus
                    .iter()
                    .filter(|g| {
                        g.fan_rpm.is_some()
                            || g.details.as_deref().and_then(|d| d.fan_percent).is_some()
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        builtin_gpu_list.sort_by_key(|g| gpu_fan_key(&g.info) != draft.gpu_key);
        let current_has_builtin = builtin_gpu_list
            .iter()
            .any(|g| gpu_fan_key(&g.info) == draft.gpu_key);

        let mut gpu_fan_rows = Vec::new();
        for (idx, g) in builtin_gpu_list.iter().enumerate() {
            let target_key = gpu_fan_key(&g.info);
            let is_self = target_key == draft.gpu_key;
            let bound = draft.profile.gpu_fans.iter().any(|k| k == &target_key);
            let pct_opt = g.details.as_deref().and_then(|d| d.fan_percent);
            let speed_text = match (g.fan_rpm, pct_opt) {
                (Some(rpm), Some(pct)) => format!("{rpm} RPM · {pct:.0}%"),
                (Some(rpm), None) => format!("{rpm} RPM"),
                (None, Some(pct)) => format!("{pct:.0}%"),
                (None, None) => "停转".to_owned(),
            };
            let active_duty = active_test.and_then(|t| match &t.target {
                FanTestTarget::Gpu(gk) if gk == &target_key => Some(t.duty),
                _ => None,
            });
            let shared_note = other_gpu_owners.get(&target_key).cloned();
            let check_dot = div()
                .size(px(16.))
                .rounded(px(4.))
                .border_1()
                .border_color(if bound { p.accent } else { p.stroke_strong })
                .bg(if bound { p.accent } else { p.control_face })
                .flex()
                .items_center()
                .justify_center()
                .text_size(theme::font(11.))
                .text_color(p.on_accent)
                .when(bound, |d| d.child("✓"));

            let toggle_key = target_key.clone();
            let test_key = target_key.clone();
            let row = div()
                .id(SharedString::from(format!("fan-gpu-row-{idx}")))
                .px(px(10.))
                .py(px(7.))
                .rounded(px(6.))
                .border_1()
                .border_color(if bound { p.accent.opacity(0.6) } else { p.stroke })
                .bg(if bound {
                    p.accent.opacity(0.08)
                } else {
                    p.layer
                })
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .id(SharedString::from(format!("fan-gpu-pick-{idx}")))
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(d) = &mut this.overlay.gpu_fan_curve {
                                if let Some(pos) =
                                    d.profile.gpu_fans.iter().position(|k| k == &toggle_key)
                                {
                                    d.profile.gpu_fans.remove(pos);
                                } else {
                                    d.profile.gpu_fans.push(toggle_key.clone());
                                    d.profile.gpu_fans.sort();
                                }
                                cx.notify();
                            }
                        }))
                        .child(check_dot)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(
                                            div()
                                                .text_color(p.ink)
                                                .truncate()
                                                .child(format!("{} 自带风扇", g.info.name)),
                                        )
                                        .when(is_self, |d| {
                                            d.child(
                                                div()
                                                    .px(px(6.))
                                                    .py(px(1.))
                                                    .rounded(px(4.))
                                                    .bg(p.accent.opacity(0.16))
                                                    .text_size(theme::font(10.5))
                                                    .text_color(p.accent)
                                                    .child("当前显卡"),
                                            )
                                        }),
                                )
                                .when_some(shared_note, |d, owner| {
                                    d.child(
                                        div()
                                            .text_size(theme::font(11.))
                                            .text_color(p.temperature)
                                            .truncate()
                                            .child(format!("同时绑定 {owner}（取更高转速）")),
                                    )
                                }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .flex_shrink_0()
                        .child(
                            div()
                                .text_size(theme::font(12.))
                                .text_color(p.ink)
                                .child(speed_text),
                        )
                        .child(self.identify_test_buttons(
                            &format!("fan-gpu-{idx}"),
                            active_duty,
                            !kernel_ready || g.info.pci_bus().is_none(),
                            move |this, duty, window, cx| {
                                this.toggle_identify_test(
                                    FanTestTarget::Gpu(test_key.clone()),
                                    duty,
                                    window,
                                    cx,
                                );
                            },
                            cx,
                        )),
                );
            gpu_fan_rows.push(row);
        }

        let gpu_fans_section = (!gpu_fan_rows.is_empty()).then(|| {
            let subtitle = if current_has_builtin {
                "NVAPI 原生控速 · 关闭或退出 6 秒后自动回归显卡智能风控"
            } else {
                "当前显卡为被动散热无自带风扇，以下列出本机已识别显卡的自带风扇"
            };
            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(8.))
                        .child(div().text_color(p.ink).child("显卡自带风扇"))
                        .child(
                            div()
                                .text_size(theme::font(11.5))
                                .text_color(p.muted)
                                .child(subtitle),
                        ),
                )
                .children(gpu_fan_rows)
        });

        let channels_grid = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_color(p.ink)
                            .child("绑定主板风扇通道（支持多选 · 点「停转 / 100%」核对实物扇叶）"),
                    )
                    .child(
                        div()
                            .text_size(theme::font(11.5))
                            .text_color(p.muted)
                            .child(format!("再点一次 / 关窗 / {TEST_IDENTIFY_SECS} 秒自动还原")),
                    ),
            )
            .child(
                div()
                    .grid()
                    .grid_cols(2)
                    .gap(px(6.))
                    .children(channel_rows),
            );

        let conflict_note = (draft.profile.enabled
            && (!draft.profile.channels.is_empty() || !draft.profile.gpu_fans.is_empty()))
        .then(|| {
            div()
                .px(px(10.))
                .py(px(6.))
                .rounded(px(6.))
                .bg(p.layer_strong)
                .text_size(theme::font(11.5))
                .text_color(p.muted)
                .child("防冲突提醒：接管生效后请确保外部 test-fan 未同时启用相同通道（如 nct:0 或 gpu:0），避免双软件反复抢写风扇。")
        });

        let chart_section = self.fan_curve_chart(&draft, driving_temp, cx);

        let selected_idx = draft
            .selected_point
            .min(draft.profile.points.len().saturating_sub(1));
        let sel_pt = draft
            .profile
            .points
            .get(selected_idx)
            .copied()
            .unwrap_or_default();
        let can_add = draft.profile.points.len() < MAX_CURVE_POINTS;
        let can_remove = draft.profile.points.len() > 2;

        let point_bar = div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .child(
                        div()
                            .text_size(theme::font(12.))
                            .text_color(p.ink)
                            .child(format!(
                                "节点 #{}：{}°C · {}%",
                                selected_idx + 1,
                                sel_pt.temp as i32,
                                sel_pt.duty as i32
                            )),
                    )
                    .child(self.nudge_point_btn("fan-temp-minus", "-2°C", -2., 0., cx))
                    .child(self.nudge_point_btn("fan-temp-plus", "+2°C", 2., 0., cx))
                    .child(self.nudge_point_btn("fan-duty-minus", "-5%", 0., -5., cx))
                    .child(self.nudge_point_btn("fan-duty-plus", "+5%", 0., 5., cx))
                    .child(
                        self.btn_small("fan-pt-add", "+ 插入节点", None, Tone::Plain)
                            .inert_dimmed(!can_add)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let Some(d) = &mut this.overlay.gpu_fan_curve else {
                                    return;
                                };
                                if d.profile.points.len() >= MAX_CURVE_POINTS {
                                    return;
                                }
                                let idx = d
                                    .selected_point
                                    .min(d.profile.points.len().saturating_sub(1));
                                let (new_temp, new_duty) = if idx + 1 < d.profile.points.len() {
                                    let a = d.profile.points[idx];
                                    let b = d.profile.points[idx + 1];
                                    (((a.temp + b.temp) * 0.5).round(), ((a.duty + b.duty) * 0.5).round())
                                } else {
                                    let last = d.profile.points[idx];
                                    let prev = d.profile.points[idx.saturating_sub(1)];
                                    (((prev.temp + last.temp) * 0.5).round(), ((prev.duty + last.duty) * 0.5).round())
                                };
                                d.profile.points.push(FanCurvePoint::new(new_temp, new_duty));
                                normalize_points(&mut d.profile.points);
                                if let Some(pos) = d
                                    .profile
                                    .points
                                    .iter()
                                    .position(|pt| (pt.temp - new_temp).abs() < 0.6)
                                {
                                    d.selected_point = pos;
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        self.btn_small("fan-pt-del", "删除节点", None, Tone::Plain)
                            .inert_dimmed(!can_remove)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let Some(d) = &mut this.overlay.gpu_fan_curve else {
                                    return;
                                };
                                if d.profile.points.len() <= 2 {
                                    return;
                                }
                                let idx = d.selected_point.min(d.profile.points.len() - 1);
                                d.profile.points.remove(idx);
                                d.select_clamped();
                                cx.notify();
                            })),
                    ),
            )
            .child(
                self.btn_small("fan-preset-v100", "填入 V100 推荐曲线", None, Tone::Plain)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(d) = &mut this.overlay.gpu_fan_curve {
                            d.profile.points = default_v100_points();
                            d.selected_point = 0;
                            cx.notify();
                        }
                    })),
            );

        let body = div()
            .pt(px(22.))
            .px(px(24.))
            .pb(px(16.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .text_size(theme::font(13.))
            .line_height(theme::line_height())
            .child(header)
            .children(kernel_warning)
            .child(takeover_card)
            .children(gpu_fans_section)
            .child(channels_grid)
            .children(conflict_note)
            .child(chart_section)
            .child(point_bar);

        let footer = self
            .dialog_footer()
            .child(
                self.btn(format!("modal-{id}-reset"), "重置本卡默认", None, Tone::Plain)
                    .on_click(cx.listener(|this, _, _, cx| this.reset_gpu_fan_curve(cx))),
            )
            .child(div().flex_1())
            .child(
                self.btn(
                    format!("modal-{id}-apply"),
                    "保存并应用",
                    None,
                    Tone::Accent,
                )
                .min_w(px(108.))
                .track_focus(&self.primary_focus(id, cx))
                .on_click(cx.listener(|this, _, window, cx| this.save_gpu_fan_curve(window, cx))),
            )
            .child(
                self.btn(
                    format!("modal-{id}-cancel"),
                    label("common.cancel"),
                    None,
                    Tone::Plain,
                )
                .min_w(px(88.))
                .on_click(cx.listener(|this, _, window, cx| this.close_overlay(window, cx))),
            );

        dialog
            .child(self.dialog_body(id).child(body))
            .footer(self.measure(id, 1).child(footer))
    }

    fn toggle_identify_test(
        &mut self,
        target: FanTestTarget,
        duty: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let now = Instant::now();
        let ttl = Duration::from_secs(TEST_IDENTIFY_SECS);
        let already_same = self.overlay.gpu_fan_curve.as_ref().is_some_and(|d| {
            d.active_test.as_ref().is_some_and(|t| {
                t.target == target
                    && (t.duty - duty).abs() < 0.5
                    && now.saturating_duration_since(t.at) < ttl
            })
        });
        if already_same {
            if let Some(d) = &mut self.overlay.gpu_fan_curve {
                d.active_test = None;
            }
            self.act(FrontendAction::ClearFanTest, window, cx);
            cx.notify();
            return;
        }
        if let Some(d) = &mut self.overlay.gpu_fan_curve {
            d.active_test = Some(ActiveTestBadge {
                target: target.clone(),
                duty,
                at: now,
            });
        }
        match target {
            FanTestTarget::Board(channel) => {
                self.act(FrontendAction::TestBoardFan { channel, duty }, window, cx);
            }
            FanTestTarget::Gpu(gpu_key) => {
                self.act(FrontendAction::TestGpuFan { gpu_key, duty }, window, cx);
            }
        }
        cx.notify();
    }

    fn identify_test_buttons(
        &self,
        id_prefix: &str,
        active_duty: Option<f32>,
        disabled: bool,
        on_toggle: impl Fn(&mut Desktop, f32, &mut Window, &mut Context<Desktop>) + Clone + 'static,
        cx: &Context<Self>,
    ) -> AnyElement {
        let is_stopping = active_duty.is_some_and(|d| d <= 0.5);
        let is_maxing = active_duty.is_some_and(|d| d >= 99.5);
        let on_stop = on_toggle.clone();
        let on_max = on_toggle;
        div()
            .flex()
            .items_center()
            .gap(px(4.))
            .child(
                self.btn_small(
                    format!("{id_prefix}-stop"),
                    if is_stopping { "停转中" } else { "停转" },
                    None,
                    if is_stopping { Tone::Danger } else { Tone::Plain },
                )
                .inert_dimmed(disabled)
                .on_click(cx.listener(move |this, _, window, cx| on_stop(this, 0.0, window, cx))),
            )
            .child(
                self.btn_small(
                    format!("{id_prefix}-max"),
                    if is_maxing { "满速中" } else { "100%" },
                    None,
                    if is_maxing { Tone::Accent } else { Tone::Plain },
                )
                .inert_dimmed(disabled)
                .on_click(cx.listener(move |this, _, window, cx| on_max(this, 100.0, window, cx))),
            )
            .into_any_element()
    }

    fn nudge_point_btn(
        &self,
        id: &'static str,
        caption: &'static str,
        dt: f32,
        dd: f32,
        cx: &Context<Self>,
    ) -> AnyElement {
        self.btn_small(id, caption, None, Tone::Plain)
            .on_click(cx.listener(move |this, _, _, cx| {
                let Some(d) = &mut this.overlay.gpu_fan_curve else {
                    return;
                };
                if d.profile.points.is_empty() {
                    return;
                }
                let idx = d.selected_point.min(d.profile.points.len() - 1);
                let min_t = if idx == 0 {
                    CURVE_MIN_TEMP
                } else {
                    d.profile.points[idx - 1].temp + 1.0
                };
                let max_t = if idx + 1 >= d.profile.points.len() {
                    CURVE_MAX_TEMP
                } else {
                    d.profile.points[idx + 1].temp - 1.0
                };
                let pt = &mut d.profile.points[idx];
                pt.temp = (pt.temp + dt).clamp(min_t, max_t);
                pt.duty = (pt.duty + dd).clamp(0., 100.);
                cx.notify();
            }))
            .into_any_element()
    }

    fn fan_curve_chart(
        &self,
        draft: &GpuFanCurveDraft,
        live_temp: Option<f32>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let p = self.nav.palette;
        let points = draft.profile.points.clone();
        let selected = draft
            .selected_point
            .min(points.len().saturating_sub(1));
        let bounds_cell = draft.chart_bounds.clone();

        let chart_canvas = canvas(
            move |laid, _, _| {
                bounds_cell.set(Some(laid));
                laid
            },
            move |bounds, _, window, cx| {
                let (x0, y0, w, h) = plot_area(bounds);
                let grid_color = p.stroke.opacity(0.65);
                let paint_axis_label =
                    |text_str: String, origin: Point<Pixels>, window: &mut Window, cx: &mut App| {
                        let mut style = window.text_style();
                        style.color = p.muted.into();
                        let len = text_str.len();
                        let run = window.text_system().shape_line(
                            SharedString::from(text_str),
                            theme::font(10.5),
                            &[style.to_run(len)],
                            None,
                        );
                        let _ = run.paint(origin, px(14.), TextAlign::Left, None, window, cx);
                    };

                // Horizontal duty grid lines (0..100 step 20) & Y labels.
                for pct in [0, 20, 40, 60, 80, 100] {
                    let y = duty_to_y(pct as f32, y0, h);
                    window.paint_quad(gpui_kit::fill(
                        Bounds::new(point(px(x0), px(y)), size(px(w), px(1.))),
                        grid_color,
                    ));
                    paint_axis_label(
                        format!("{pct}%"),
                        point(px(f32::from(bounds.left()) + 4.), px(y - 7.)),
                        window,
                        cx,
                    );
                }

                // Vertical temperature grid lines (20..100 step 10) & X labels.
                for temp in (20..=100).step_by(10) {
                    let x = temp_to_x(temp as f32, x0, w);
                    window.paint_quad(gpui_kit::fill(
                        Bounds::new(point(px(x), px(y0)), size(px(1.), px(h))),
                        grid_color,
                    ));
                    paint_axis_label(
                        format!("{temp}°"),
                        point(px(x - 10.), px(y0 + h + 6.)),
                        window,
                        cx,
                    );
                }

                if !points.is_empty() {
                    let first_x = temp_to_x(points[0].temp, x0, w);
                    let first_y = duty_to_y(points[0].duty, y0, h);
                    let last = points[points.len() - 1];
                    let last_x = temp_to_x(last.temp, x0, w);
                    let last_y = duty_to_y(last.duty, y0, h);
                    let bottom = y0 + h;

                    // Fill under curve including flat clamps to 20°C and 100°C.
                    let mut area = PathBuilder::fill();
                    area.move_to(point(px(x0), px(bottom)));
                    area.line_to(point(px(x0), px(first_y)));
                    area.line_to(point(px(first_x), px(first_y)));
                    for pt in &points {
                        area.line_to(point(px(temp_to_x(pt.temp, x0, w)), px(duty_to_y(pt.duty, y0, h))));
                    }
                    area.line_to(point(px(last_x), px(last_y)));
                    area.line_to(point(px(x0 + w), px(last_y)));
                    area.line_to(point(px(x0 + w), px(bottom)));
                    area.close();
                    if let Ok(path) = area.build() {
                        window.paint_path(
                            path,
                            linear_gradient(
                                180.,
                                linear_color_stop(p.accent.opacity(0.24), 0.),
                                linear_color_stop(p.accent.opacity(0.02), 1.),
                            ),
                        );
                    }

                    // Curve stroke across [20°C..100°C].
                    let mut line = PathBuilder::stroke(px(2.2));
                    line.move_to(point(px(x0), px(first_y)));
                    line.line_to(point(px(first_x), px(first_y)));
                    for pt in &points {
                        line.line_to(point(px(temp_to_x(pt.temp, x0, w)), px(duty_to_y(pt.duty, y0, h))));
                    }
                    line.line_to(point(px(x0 + w), px(last_y)));
                    if let Ok(path) = line.build() {
                        window.paint_path(path, p.accent);
                    }
                }

                // Live GPU operating point marker.
                if let Some(temp) = live_temp {
                    let clamped_t = temp.clamp(CURVE_MIN_TEMP, CURVE_MAX_TEMP);
                    let lx = temp_to_x(clamped_t, x0, w);
                    let ld = evaluate_curve(&points, clamped_t);
                    let ly = duty_to_y(ld, y0, h);
                    window.paint_quad(gpui_kit::fill(
                        Bounds::new(point(px(lx - 0.75), px(y0)), size(px(1.5), px(h))),
                        p.temperature.opacity(0.75),
                    ));
                    let r = 4.5;
                    window.paint_quad(
                        gpui_kit::fill(
                            Bounds::new(point(px(lx - r), px(ly - r)), size(px(r * 2.), px(r * 2.))),
                            p.temperature,
                        )
                        .corner_radii(px(r)),
                    );
                }

                // Draggable vertex handles.
                for (i, pt) in points.iter().enumerate() {
                    let cx_pos = temp_to_x(pt.temp, x0, w);
                    let cy_pos = duty_to_y(pt.duty, y0, h);
                    let is_sel = i == selected;
                    if is_sel {
                        let outer_r = 8.0;
                        window.paint_quad(
                            gpui_kit::fill(
                                Bounds::new(
                                    point(px(cx_pos - outer_r), px(cy_pos - outer_r)),
                                    size(px(outer_r * 2.), px(outer_r * 2.)),
                                ),
                                p.accent.opacity(0.28),
                            )
                            .corner_radii(px(outer_r)),
                        );
                    }
                    let inner_r = if is_sel { 5.0 } else { 4.2 };
                    window.paint_quad(
                        gpui_kit::fill(
                            Bounds::new(
                                point(px(cx_pos - inner_r), px(cy_pos - inner_r)),
                                size(px(inner_r * 2.), px(inner_r * 2.)),
                            ),
                            if is_sel { p.on_accent } else { p.accent },
                        )
                        .corner_radii(px(inner_r)),
                    );
                    if is_sel {
                        window.paint_quad(
                            gpui_kit::outline(
                                Bounds::new(
                                    point(px(cx_pos - inner_r), px(cy_pos - inner_r)),
                                    size(px(inner_r * 2.), px(inner_r * 2.)),
                                ),
                                p.accent,
                                BorderStyle::Solid,
                            )
                            .corner_radii(px(inner_r)),
                        );
                    }
                }
            },
        );

        div()
            .id("fan-curve-canvas-wrap")
            .w_full()
            .h(px(PLOT_HEIGHT))
            .rounded(px(8.))
            .bg(p.chart_surface)
            .border_1()
            .border_color(p.stroke)
            .cursor_pointer()
            .child(chart_canvas.size_full())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    let Some(d) = &mut this.overlay.gpu_fan_curve else {
                        return;
                    };
                    let Some(outer) = d.chart_bounds.get() else {
                        return;
                    };
                    let (x0, y0, w, h) = plot_area(outer);
                    let click_x = f32::from(event.position.x);
                    let click_y = f32::from(event.position.y);
                    let mut best: Option<(usize, f32)> = None;
                    for (i, pt) in d.profile.points.iter().enumerate() {
                        let dx = temp_to_x(pt.temp, x0, w) - click_x;
                        let dy = duty_to_y(pt.duty, y0, h) - click_y;
                        let dist2 = dx * dx + dy * dy;
                        if best.is_none_or(|(_, bd)| dist2 < bd) {
                            best = Some((i, dist2));
                        }
                    }
                    if let Some((idx, dist2)) = best
                        && dist2 <= 22. * 22.
                    {
                        d.selected_point = idx;
                        d.dragging_point = Some(idx);
                        cx.notify();
                    } else if let Some((idx, _)) = best {
                        d.selected_point = idx;
                        cx.notify();
                    }
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                let Some(d) = &mut this.overlay.gpu_fan_curve else {
                    return;
                };
                let Some(idx) = d.dragging_point else {
                    return;
                };
                let Some(outer) = d.chart_bounds.get() else {
                    return;
                };
                if idx >= d.profile.points.len() {
                    return;
                }
                let (raw_temp, duty) = screen_to_curve(outer, event.position);
                let min_t = if idx == 0 {
                    CURVE_MIN_TEMP
                } else {
                    d.profile.points[idx - 1].temp + 1.0
                };
                let max_t = if idx + 1 >= d.profile.points.len() {
                    CURVE_MAX_TEMP
                } else {
                    d.profile.points[idx + 1].temp - 1.0
                };
                d.profile.points[idx] = FanCurvePoint::new(raw_temp.clamp(min_t, max_t), duty);
                d.selected_point = idx;
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if let Some(d) = &mut this.overlay.gpu_fan_curve {
                        d.dragging_point = None;
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if let Some(d) = &mut this.overlay.gpu_fan_curve {
                        d.dragging_point = None;
                        cx.notify();
                    }
                }),
            )
            .into_any_element()
    }
}
