//! 将单个 librime 会话封装为 `ipc-core` 的 `Engine` 实现。

use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

use weasel_common::{
    input::{
        Action, Composition, Mode, Output,
        proto::{self, candidate_action::Action as Click},
    },
    message::{
        InputKey, KeyEventResponse, ModeIndicator, ModeIndicatorReason, RendererEvent,
        RendererEventAction,
    },
};
use weasel_ipc_core::server::{Engine, Reaction};

use super::service::Shared;
use crate::librime::{RELEASE_MASK, RimeSession};

/// 模式提示的等待超时时间，超时后即使收到迟到的 Layout 也不再显示旧的模式提示。
const INDICATOR_TIMEOUT: Duration = Duration::from_millis(800);
/// 最多记录的当前按下按键数。由于按键释放时的键码可能与按下时不同，超限时需要淘汰最早的残留记录。
const MAX_HELD_KEYS: usize = 16;
/// 单次上屏文本的最大字节数；超出上限时整条丢弃而不做截断。
const MAX_TEXT_BYTES: usize = 64 * 1024;

pub(crate) struct RimeIme {
    session: RimeSession,
    shared: Rc<Shared>,
    inline_preedit: bool,
    held: Vec<i32>,
    /// 处于隐私输入框时，记录进入前的 `private_mode`，离开后恢复，避免覆盖用户自己的设置。
    outer_private_mode: Option<bool>,
    /// 最近一次从 librime 读取的完整输入状态，用于生成候选窗渲染快照。
    view: KeyEventResponse,
    indicator: Option<PendingIndicator>,
    /// 最近一次输出上报给 TIP 的 composition。由于文本形态取决于当时 Renderer 是否支持外置 preedit，不能在后续状态变化时临时重算，必须缓存原值。
    reported: Option<Composition>,
}

struct PendingIndicator {
    content: ModeIndicator,
    expires_at: Instant,
}

impl RimeIme {
    pub fn new(session: RimeSession, shared: Rc<Shared>, inline_preedit: bool) -> Self {
        Self {
            session,
            shared,
            inline_preedit,
            held: Vec::new(),
            outer_private_mode: None,
            view: KeyEventResponse::default(),
            indicator: None,
            reported: None,
        }
    }

    pub fn view(&self) -> KeyEventResponse {
        KeyEventResponse {
            ascii_mode: Some(self.mode().is_ascii()),
            external_preedit: self.shows_preedit_in_renderer(),
            ..self.view.clone()
        }
    }

    /// 发起一次模式提示请求，返回提示 ID 以便 TIP 上报光标锚点后显示当前中英文模式。
    pub fn request_indicator(&mut self, reason: ModeIndicatorReason) -> Option<u64> {
        if self.view.composing || !self.shared.indicator_policy.allows(reason) {
            return None;
        }
        let id = self.shared.allocate_indicator();
        self.indicator = Some(PendingIndicator {
            content: ModeIndicator {
                id,
                ascii_mode: self.mode().is_ascii(),
                reason: reason.into(),
            },
            expires_at: Instant::now() + INDICATOR_TIMEOUT,
        });
        Some(id)
    }

    pub fn take_indicator(&mut self, id: u64) -> Option<ModeIndicator> {
        let pending = self.indicator.take_if(|pending| pending.content.id == id)?;
        (Instant::now() < pending.expires_at && !self.view.composing).then_some(pending.content)
    }

    fn shows_preedit_in_renderer(&self) -> bool {
        self.view.composing && !self.inline_preedit && self.shared.renderer.supports_preedit()
    }

    /// 按输入框的要求切换 `private_mode`；始于隐私输入框的 composition 在结束前始终保持开启。
    fn follow_privacy(&mut self, is_private: bool) {
        match self.outer_private_mode {
            None if is_private => {
                self.outer_private_mode = Some(self.session.set_private_mode(true));
            }
            Some(outer) if !is_private && !self.view.composing => {
                self.session.set_private_mode(outer);
                self.outer_private_mode = None;
            }
            _ => {}
        }
    }

    fn key(&mut self, key: proto::Key) -> KeyEventResponse {
        self.held.retain(|&held| held != key.keycode);
        let mut modifiers = key.modifiers;
        if key.released {
            modifiers |= RELEASE_MASK;
        } else {
            self.follow_privacy(key.is_private);
            if self.held.len() == MAX_HELD_KEYS {
                self.held.remove(0);
            }
            self.held.push(key.keycode);
        }
        self.session.process_key(&InputKey {
            keycode: key.keycode,
            modifiers,
            ..Default::default()
        })
    }

    fn click(&mut self, action: proto::CandidateAction) -> KeyEventResponse {
        let (action, item_index) = match action.action {
            Some(Click::Select(index)) => (RendererEventAction::ItemInvoked, index),
            Some(Click::PagePrevious(_)) => (RendererEventAction::NavigatePrevious, 0),
            Some(Click::PageNext(_)) => (RendererEventAction::NavigateNext, 0),
            Some(Click::Dismiss(_)) => (RendererEventAction::Dismiss, 0),
            Some(Click::OpenEmojiPanel(_)) => (RendererEventAction::OpenEmojiPanel, 0),
            None => (RendererEventAction::Unspecified, 0),
        };
        self.session.process_renderer_event(&RendererEvent {
            action: action.into(),
            item_index,
            ..Default::default()
        })
    }

    /// 若启用了全局共享 ASCII 模式，在处理输入前先将本会话同步为全局模式。
    fn load_mode(&mut self) {
        if let Some(ascii) = self.shared.global_ascii.get() {
            self.session.set_ascii_mode(ascii);
        }
    }

    fn store_mode(&mut self) {
        if self.shared.global_ascii.get().is_some() {
            let ascii = self.session.is_ascii_mode();
            self.shared.global_ascii.set(Some(ascii));
        }
    }

    fn inline_preview(&self) -> Option<String> {
        self.shared
            .previews_commit
            .then(|| self.session.commit_preview())
            .flatten()
    }

    /// 生成传给 TIP 的当前页候选；未在组字或文本总长超限时返回空页。
    fn candidate_page(&self) -> proto::CandidatePage {
        let candidates = &self.view.candidates;
        let bytes: usize = candidates
            .iter()
            .map(|candidate| candidate.text.len())
            .sum();
        if !self.view.composing || bytes > MAX_TEXT_BYTES {
            return proto::CandidatePage::default();
        }
        proto::CandidatePage {
            candidates: candidates
                .iter()
                .map(|candidate| candidate.text.clone())
                .collect(),
            selected: self.view.selected_candidate,
        }
    }

    fn current_composition(&self) -> Option<Composition> {
        self.view.composing.then(|| {
            let raw_input = self.view.raw_input.clone().unwrap_or_default();
            let (preedit, cursor_utf16) = if let Some(preview) = self.inline_preview() {
                let end = preview.encode_utf16().count() as u32;
                (preview, end)
            } else {
                (self.view.composition.clone(), self.view.composition_cursor)
            };
            if self.shows_preedit_in_renderer() {
                Composition {
                    preedit: String::new(),
                    cursor_utf16: 0,
                    raw_input,
                    renderer_preedit: Some(proto::RendererPreedit {
                        text: preedit,
                        cursor_utf16,
                    }),
                }
            } else {
                Composition {
                    preedit,
                    cursor_utf16,
                    raw_input,
                    renderer_preedit: None,
                }
            }
        })
    }
}

impl Engine for RimeIme {
    type Action = Action;
    type Mode = Mode;
    type Output = Output;
    type Composition = Composition;

    fn is_release(action: &Action) -> bool {
        matches!(action, Action::Key(key) if key.released)
    }

    fn reset(&mut self) {
        self.load_mode();
        self.session.reset(self.held.drain(..));
        self.store_mode();
        self.view = KeyEventResponse::default();
        self.reported = None;
    }

    fn composition(&self) -> Option<Composition> {
        self.reported.clone()
    }

    fn mode(&self) -> Mode {
        let global = self.shared.global_ascii.get();
        Mode::from_ascii(global.unwrap_or_else(|| self.session.is_ascii_mode()))
    }

    /// 在未启用全局共享 ASCII 模式时应用客户端同步的模式；启用全局模式时忽略，避免后台应用携带的过时状态覆盖当前全局模式。
    fn set_mode(&mut self, mode: Mode) {
        if self.shared.global_ascii.get().is_none() {
            self.session.set_ascii_mode(mode.is_ascii());
        }
    }

    fn process(&mut self, action: Action) -> Reaction<Output> {
        self.load_mode();
        let mode = self.mode();
        let is_key_down = matches!(action, Action::Key(key) if !key.released);
        let mut response = match action {
            Action::Key(key) => self.key(key),
            Action::Candidate(action) => self.click(action),
            Action::SetMode(mode) => self.session.set_ascii_mode_response(mode.is_ascii()),
            Action::Unknown => KeyEventResponse::default(),
        };
        self.store_mode();

        let handled = response.eaten || !(is_key_down || action == Action::Unknown);
        let commit = limited(std::mem::take(&mut response.commit_text));
        let open_emoji_panel = response.open_emoji_panel;
        let candidates_changed = response.state_updated && {
            let shown = (
                self.view.composing,
                self.view.page_start,
                &self.view.candidates,
            );
            shown
                != (
                    response.composing,
                    response.page_start,
                    &response.candidates,
                )
        };
        if response.state_updated {
            self.view = response;
        }
        let mode_indicator = (self.mode() != mode)
            .then(|| self.request_indicator(ModeIndicatorReason::UserSwitch))
            .flatten();
        self.reported = self.current_composition();
        Reaction {
            output: Output {
                handled,
                commit,
                composition: self.reported.clone(),
                candidates: self.candidate_page(),
                open_emoji_panel,
                mode_indicator,
            },
            candidates_changed,
        }
    }
}

fn limited(text: String) -> String {
    if text.len() > MAX_TEXT_BYTES {
        tracing::error!(bytes = text.len(), "engine text is too long; dropped");
        return String::new();
    }
    text
}

/// 分配全局单调递增的模式提示 ID；`0` 保留表示无请求，回绕时跳过 `0`。
pub(super) fn allocate(next: &Cell<u64>) -> u64 {
    let id = next.get();
    next.set(id.wrapping_add(1).max(1));
    id
}
