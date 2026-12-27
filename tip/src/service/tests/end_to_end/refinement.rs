//! 导出编辑、连续轨迹与布局观测，供 verification/tsf/check.py 与 TSF 规约比对。
use super::super::trace;
use super::*;
use crate::service::context::ContextState;
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc};

#[derive(serde::Deserialize)]
struct Cases {
    edits: Vec<String>,
    updates: Vec<(String, String)>,
    traces: BTreeMap<String, Vec<(String, String)>>,
}

fn reset_writes() {
    trace::WRITE_VISIT.take();
    trace::WRITE_CALLBACKS.set(0);
    trace::SYNC_WRITES.set(0);
}

impl Desk {
    // 测试引擎约定：已上屏文本为大写，未上屏的 preedit 为小写。
    fn observed_text(&self) -> (String, String) {
        let text = self.text(0);
        let boundary = text.bytes().take_while(u8::is_ascii_uppercase).count();
        let (written, shown) = text.split_at(boundary);
        assert!(shown.bytes().all(|c| c.is_ascii_lowercase()));
        assert_eq!(self.is_composing(), !shown.is_empty());
        (written.to_ascii_lowercase(), shown.to_owned())
    }

    fn write_event(&self, state: &Arc<ContextState>, action: &str) -> &'static str {
        assert!(state.edit_requested.load(Ordering::Acquire));
        assert_eq!(trace::WRITE_CALLBACKS.get(), 0);
        assert_eq!(trace::SYNC_WRITES.get(), 0);
        if action == "request" {
            self.service
                .edit_now(state, &self.service.to_interface())
                .unwrap();
            assert_eq!(trace::SYNC_WRITES.take(), 1);
            assert_eq!(trace::WRITE_VISIT.take(), None);
            assert_eq!(trace::WRITE_CALLBACKS.take(), 0);
            assert!(state.edit_requested.load(Ordering::Acquire));
            return "request";
        }

        let visit = state.visit.load(Ordering::Acquire);
        let composing = self.is_composing();
        if matches!(action, "composition" | "restart") {
            self.store().start_refusals.set(1);
        }
        let refusals = self.store().start_refusals.get();
        self.store().grant();
        assert_eq!(self.store().start_refusals.get(), 0);
        assert_eq!(trace::SYNC_WRITES.take(), 0);
        assert_eq!(trace::WRITE_CALLBACKS.take(), 1);
        if trace::WRITE_VISIT.take().unwrap() != visit {
            return "stale";
        }
        match (refusals, composing) {
            (0, _) => "none",
            (_, true) => "restart",
            (_, false) => "composition",
        }
    }

    fn observe_edit(&self, case: &str, commits: &[String]) {
        self.wait_for("所有回复已处理，写锁仍挂起", || self.queued());
        let (count, target) = self.pending_edit();
        assert_eq!(count, commits.len());
        let (body, before) = self.observed_text();
        assert!(body.is_empty());
        let state = self.service.focused_state().unwrap().unwrap();
        reset_writes();
        let action = match case {
            "write" => "none",
            "refused" => "request",
            "declined" => "composition",
            _ => case,
        };
        assert_eq!(self.write_event(&state, action), action);
        let pending = state.edit_requested.load(Ordering::Acquire);
        let (left, next) = self.pending_edit();
        // 此处只能观测剩余队列长度，按后缀切片推算未交付项；实际内容由后续写入验证。
        let rest = &commits[commits.len() - left..];
        let (written, after) = self.observed_text();
        println!(
            "TSF_EDIT {}",
            json!([
                case, commits, before, target, written, rest, after, next, pending
            ])
        );
    }
}

fn commits(keys: &str) -> Vec<String> {
    let mut words = keys.split(' ');
    words.next_back();
    words.map(|word| format!("t{word}")).collect()
}

#[test]
#[ignore = "由 verification/tsf/check.py 收集转移"]
fn export_tsf_edits() -> serde_json::Result<()> {
    let cases: Cases =
        serde_json::from_str(include_str!("../../../../../verification/tsf/cases.json"))?;
    for keys in &cases.edits {
        let commits = commits(keys);
        for case in ["write", "refused", "declined", "stale"] {
            let desk = Desk::new();
            desk.store().set_editing(Editing::Postponed);
            if case == "stale" {
                // 先在原 visit 排队一次写请求，再通过 push/pop context 推进 visit，制造过期请求。
                desk.type_keys("x");
                desk.wait_for("旧请求排队", || desk.queued());
                let base = &desk.documents[0];
                let top = push_context(base.manager.clone(), desk.client);
                unsafe { base.manager.Pop(0) }.ok().unwrap();
                assert!(desk.service.find_context(&top.context).unwrap().is_none());
            }
            desk.type_keys(keys);
            desk.observe_edit(case, &commits);
            if case != "write" {
                desk.observe_edit("write", &commits);
            }
        }
    }
    for (before, extra) in &cases.updates {
        let desk = Desk::new();
        desk.type_keys(before);
        desk.wait_for_text(0, before);
        desk.store().set_editing(Editing::Postponed);
        desk.type_keys(extra);
        desk.observe_edit("write", &commits(&format!("{before}{extra}")));
    }
    for (case, steps) in &cases.traces {
        export_tsf_trace(case, steps);
    }
    Ok(())
}

fn export_tsf_trace(case: &str, steps: &[(String, String)]) {
    reset_writes();
    let desk = Desk::new();
    desk.store().set_editing(Editing::Postponed);
    let state = desk.service.focused_state().unwrap().unwrap();
    let visit = state.visit.load(Ordering::Acquire);

    let record = |keys: &str, event: &str| {
        assert!(state.is_same_visit(visit) && desk.service.is_focused(&state).unwrap());
        let pending = state.edit_requested.load(Ordering::Acquire);
        let (count, target) = desk.pending_edit();
        let (written, shown) = desk.observed_text();
        println!(
            "TSF_TRACE {}",
            json!([case, event, keys, written, shown, target, count, pending])
        );
    };

    let mut previous = "";
    for (keys, action) in steps {
        let mut queued = desk.pending_edit().0;
        for chunk in keys.strip_prefix(previous).unwrap().split_inclusive(' ') {
            desk.type_keys(chunk);
            if chunk.ends_with(' ') {
                queued += 1;
                desk.wait_for("上屏结果已排队", || desk.queued());
                assert_eq!(desk.pending_edit(), (queued, String::new()));
            }
        }
        previous = keys;
        desk.wait_for("所有回复已处理，写锁仍挂起", || desk.queued());
        record(keys, "ready");
        let event = desk.write_event(&state, action);
        assert_eq!(event, action, "{case} {keys:?}");
        record(keys, event);

        if matches!(event, "none" | "restart") {
            let (body, target) = keys.rsplit_once(' ').unwrap_or(("", keys));
            let mut expected = body.replace(' ', "").to_ascii_uppercase();
            if event == "none" {
                expected.push_str(target);
            }
            assert_eq!(desk.text(0), expected);
        }
    }
    assert!(!desk.has_text_to_write());
}

#[test]
#[ignore = "由 verification/tsf/check.py --layout 收集连续定位"]
fn export_tsf_layout() -> windows_core::Result<()> {
    let desk = Desk::new();
    desk.type_keys("n");
    desk.wait_for("首次定位", || desk.server.has_anchor());
    let sink: ITfTextLayoutSink = desk.service.to_interface();
    let context = &desk.documents[0].context;
    let view = unsafe { context.GetActiveView()? };
    let probe = |[x, y, w, h]: [i32; 4],
                 clipped: bool,
                 [left, top, right, bottom]: [i32; 4]|
     -> windows_core::Result<_> {
        desk.store().screen.set(RECT {
            left,
            top,
            right,
            bottom,
        });
        desk.store().rect.set(Some(RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        }));
        desk.store().clipped.set(clipped);
        trace::PLACEMENT.take();
        unsafe { sink.OnLayoutChange(context, TF_LC_CHANGE, &view) }.ok()?;
        desk.wait_for("布局取样", || {
            desk.store().grant();
            trace::PLACEMENT.get().is_some()
        });
        Ok(
            match trace::PLACEMENT
                .take()
                .ok_or(windows_core::Error::from_hresult(crate::boundary::E_FAIL))?
            {
                trace::Placement::Retain => json!("retain"),
                trace::Placement::Publish(anchor) => json!(anchor),
            },
        )
    };
    let grid = |screens: &[[i32; 4]],
                xs: &[i32],
                ys: &[i32],
                widths: &[i32],
                heights: &[i32]|
     -> windows_core::Result<()> {
        for &screen in screens {
            for &x in xs {
                for &y in ys {
                    for &w in widths {
                        for &h in heights {
                            for clipped in [false, true] {
                                for previous in [false, true] {
                                    // 用真实布局通知建立前态，避免直接改 TIP 的缓存。
                                    let before = probe(
                                        [5, 5, 0, if previous { 0 } else { 20 }],
                                        false,
                                        [0, 0, 10, 30],
                                    )?;
                                    let after = probe([x, y, w, h], clipped, screen)?;
                                    // 再次越界，观测上一步是否错误地缓存了隐藏位置。
                                    let follow = probe([10, 10, 1, 0], false, [0, 0, 10, 10])?;
                                    println!(
                                        "TSF_LAYOUT {}",
                                        json!([
                                            [x, y, w, h, clipped, screen, previous],
                                            before,
                                            after,
                                            follow
                                        ])
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    };
    let edges = [0, 5, 10];
    let sizes = [-1, 0, 1];
    grid(
        &[
            [0, 0, 10, 10],
            [5, 0, 5, 10],
            [0, 5, 10, 5],
            [10, 0, 5, 10],
            [0, 10, 10, 5],
        ],
        &edges,
        &edges,
        &sizes,
        &sizes,
    )?;
    grid(
        &[[0, 0, 0, 0], [0, 0, 2560, 1600], [-80, 10, 80, 50]],
        &[-81, -80, -79, -1, 0, 1, 79, 80, 2559, 2560],
        &[-1, 0, 1, 9, 10, 11, 49, 50, 1527, 1599, 1600],
        &[0, 1, 2, 13, 2560],
        &[0, 1, 52],
    )
}
