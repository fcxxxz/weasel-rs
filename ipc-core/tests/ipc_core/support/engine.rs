//! 行为完全确定的测试用输入法引擎，同时作为被测会话的后端引擎和无故障参考模型。

use std::{cell::Cell, mem, rc::Rc};

use weasel_ipc_core::server::{Engine, Reaction};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Key {
    Letter,
    Space,
    Enter,
    ShiftDown,
    ShiftUp,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Key(Key),
    SetMode(Mode),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Native,
    Ascii,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub handled: bool,
    pub commit: String,
    pub composition: String,
}

#[derive(Clone, Debug, Default)]
pub struct FakeEngine {
    composition: String,
    shift_held: bool,
    /// 处于组合状态时通过 Shift 切换的模式仅持续到本次组合结束，模拟 Rime 的 `inline_ascii` 行为。
    temporary_mode: bool,
    pub keeps_keys_on_reset: bool,
    pub probe: Rc<Probe>,
}

/// 暴露给测试代码观察的引擎共享状态，在引擎移交给会话后仍可读。
#[derive(Debug)]
pub struct Probe {
    pub mode: Cell<Mode>,
    /// 引擎累计处理的输入条数。
    pub processed: Cell<usize>,
    /// 引擎收到多余按键释放的次数。
    pub stray_releases: Cell<usize>,
}

impl Default for Probe {
    fn default() -> Self {
        Self {
            mode: Cell::new(Mode::Native),
            processed: Cell::default(),
            stray_releases: Cell::default(),
        }
    }
}

impl FakeEngine {
    fn end_temporary_mode(&mut self) {
        if self.composition.is_empty() && mem::take(&mut self.temporary_mode) {
            self.probe.mode.set(Mode::Native);
        }
    }
}

impl Engine for FakeEngine {
    type Action = Action;
    type Mode = Mode;
    type Output = Output;
    type Composition = String;

    fn is_release(action: &Action) -> bool {
        matches!(action, Action::Key(Key::ShiftUp))
    }

    fn reset(&mut self) {
        self.composition.clear();
        self.end_temporary_mode();
        self.shift_held &= self.keeps_keys_on_reset;
    }

    fn mode(&self) -> Mode {
        self.probe.mode.get()
    }

    fn set_mode(&mut self, mode: Mode) {
        self.probe.mode.set(mode);
    }

    fn composition(&self) -> Option<String> {
        (!self.composition.is_empty()).then(|| self.composition.clone())
    }

    fn process(&mut self, action: Action) -> Reaction<Output> {
        let before = self.composition.clone();
        let mut handled = true;
        let mut commit = String::new();
        match action {
            Action::SetMode(mode) => {
                self.set_mode(mode);
                self.temporary_mode = false;
            }
            Action::Key(Key::ShiftDown) => self.shift_held = true,
            Action::Key(Key::ShiftUp) => {
                if mem::take(&mut self.shift_held) {
                    self.set_mode(match self.mode() {
                        Mode::Native => Mode::Ascii,
                        Mode::Ascii => Mode::Native,
                    });
                    self.temporary_mode = !self.composition.is_empty();
                } else {
                    self.probe.stray_releases.update(|count| count + 1);
                }
            }
            // 按住 Shift 期间引擎不消费字母键，便于验证重置后按键状态是否已清空
            Action::Key(Key::Letter) if !self.shift_held => self.composition.push('a'),
            Action::Key(Key::Space) if !self.composition.is_empty() => {
                commit = "啊".repeat(self.composition.len());
                self.composition.clear();
            }
            Action::Key(_) => {
                handled = false;
                commit = mem::take(&mut self.composition);
            }
        }
        self.end_temporary_mode();
        self.probe.processed.update(|processed| processed + 1);
        Reaction {
            output: Output {
                handled,
                commit,
                composition: self.composition.clone(),
            },
            candidates_changed: self.composition != before,
        }
    }
}
