//! 封装每次 TSF 回调前后的通用收发与收尾流程：收取 Server 消息、推进超时状态、请求宿主执行编辑及刷新定时器。
use super::*;
use crate::keyboard;
use weasel_ipc_core::keyboard::Tick;

impl TextService {
    /// 在按键回调之外收取已到达的 Server 消息并推进超时状态机。
    pub(super) fn receive(&self, owner: &IUnknown) -> Result<()> {
        self.lock(&self.session)?.receive();
        let mut tried = None;
        loop {
            let tick = {
                let mut session = self.lock(&self.session)?;
                let tick = session.tick(false, tried);
                session.send();
                tick
            };
            let Tick::NeedsWrite(batch) = tick else {
                return Ok(());
            };
            tried = Some(batch);
            if let Some(state) = self.focused_state()? {
                self.edit_now(&state, owner)?;
            }
        }
    }

    pub(super) fn after_callback(&self, owner: &IUnknown) -> Result<()> {
        let focus_time_left = self.check_focus_return(owner)?;
        self.finish_leftovers(owner)?;
        // 先同步 UIElement 以确认宿主是否自绘候选，否则后续写入文本上报位置时会误弹候选窗
        self.publish_candidates()?;
        if let Some(state) = self.focused_state()? {
            self.request_edit(&state, owner)?;
            self.request_caret(&state, owner)?;
        }
        // 以上请求期间宿主可能切换焦点，待办请求只能交给当前的上下文
        if let Some(state) = self.focused_state()? {
            self.replay_keys()?;
            self.run_requests(&state)?;
            self.sync_mode(true)?;
        }
        self.refresh_language_bar()?;
        let time_left = self.lock(&self.session)?.arm();
        let time_left = time_left.into_iter().chain(focus_time_left).min();
        if let Some(window) = self.lock(&self.update_window)?.as_ref() {
            window.set_deadline(time_left);
        }
        Ok(())
    }

    fn replay_keys(&self) -> Result<()> {
        loop {
            let next = self.lock(&self.session)?.next_key();
            let Some((id, key)) = next else {
                return Ok(());
            };
            if keyboard::would_become_combo() {
                // 此时补发会与当前按住的修饰键组成意外快捷键，直接放弃补发并向状态机确认消费
                self.lock(&self.session)?.key_returned(id);
            } else {
                keyboard::replay(&key, id);
            }
        }
    }

    fn run_requests(&self, state: &Arc<ContextState>) -> Result<()> {
        let requests = self.lock(&self.session)?.take_requests();
        if requests.open_emoji_panel
            && let Some(window) = self.lock(&self.update_window)?.as_ref()
        {
            window.open_emoji_after_edit();
        }
        if requests.composition_layout {
            let _ = self.request_composition_layout(state);
        }
        if let Some(id) = requests.mode_indicator {
            // 无法获取插入点位置时仅跳过本次模式提示，不影响正常输入
            let _ = self.request_mode_indicator_layout(state, id);
        }
        Ok(())
    }

    /// 向更新窗口投递异步消息，促使其在后续消息循环中再次处理状态；可在任意回调中安全调用，返回投递是否成功。
    pub(super) fn wake(&self) -> bool {
        let window = self
            .update_window
            .try_lock()
            .ok()
            .and_then(|window| window.as_ref().map(|window| window.hwnd));
        window.is_some_and(|window| unsafe {
            bindings::PostMessageW(
                Some(window),
                update_window::UPDATE_MESSAGE,
                WPARAM(0),
                LPARAM(0),
            )
            .as_bool()
        })
    }
}
