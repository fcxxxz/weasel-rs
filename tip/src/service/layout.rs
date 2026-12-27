//! 查询组合锚点的 TSF 布局，并向渲染端发送带上下文和修订标识的几何信息。
//!
//! 布局通知先合并为一个异步只读编辑会话；执行时重新读取当前组合和视图，
//! 并在发出结果前复核它们没有变化，丢弃过期几何数据。
use super::{edit_session::Purpose, *};
use crate::bindings::{
    GA_ROOT, GetAncestor, LogicalToPhysicalPointForPerMonitorDPI, POINT, TF_AE_START, TF_ES_ASYNC,
};
use std::time::{Duration, Instant};
use weasel_common::input::proto::{Layout, Rect};

/// TIP 不应在 Server 已放弃提示后继续重试定位。
const MODE_INDICATOR_LAYOUT_LIFETIME: Duration = Duration::from_millis(800);

#[derive(Clone)]
/// 一次非 composition 模式提示所需的定位信息。
struct ModeIndicatorLayout {
    /// 请求时的 [`ContextState::visit`]。
    visit: u64,
    /// 与 Server 待展示请求匹配的不透明标识。
    request_id: u64,
    /// 本地重试截止时间；只由布局事件驱动，不启动轮询。
    expires_at: Instant,
}

/// 只读布局会话的用途；模式提示与组合布局不会共享版本语义。
enum LayoutPurpose {
    /// 为现有 composition 查询候选窗锚点。
    Composition { visit: u64 },
    /// 为输入前的短暂模式提示查询当前选择／插入点。
    ModeIndicator(ModeIndicatorLayout),
}

/// 返回用于定位候选窗的窄范围，避免尚未完成布局的其余组合文字影响锚点。
/// 非空组合取起始处一个字符；空组合（外部预编辑）则保持折叠在插入点。
fn composition_target_range(composition: &ITfComposition, ec: TfEditCookie) -> Result<ITfRange> {
    let composition_range = unsafe { composition.GetRange()? };
    let empty = unsafe { composition_range.IsEmpty(ec)? }.as_bool();
    let target_range = unsafe { composition_range.Clone()? };
    let hr = unsafe { target_range.Collapse(ec, TF_ANCHOR_START) };
    if hr.is_err() {
        return Err(Error::from_hresult(hr));
    }

    if empty {
        return Ok(target_range);
    }

    let mut moved = 0;
    let hr = unsafe { target_range.ShiftEnd(ec, 1, &mut moved, ptr::null()) };
    if hr.is_err() {
        return Err(Error::from_hresult(hr));
    }
    Ok(target_range)
}

/// 合并待执行的 TSF 只读会话；执行前到达的通知只刷新其上下文令牌。
#[derive(Default)]
pub(super) struct LayoutSchedule {
    /// 本次 composition 中已经得到过有效的点状锚点。
    has_point_anchor: bool,
    /// 用于区分先后排队的只读会话。
    serial: u64,
    /// 待执行 ticket 及其用途；由 edit session 持有，释放后 `Weak` 自动失效。
    pending: Option<(Weak<u64>, LayoutPurpose)>,
    /// `GetTextExt` 暂时无布局时，等待下一次布局通知重试的提示。
    retry_indicator: Option<ModeIndicatorLayout>,
}

type Ticket = Arc<u64>;

impl LayoutSchedule {
    fn submit(&mut self, purpose: LayoutPurpose) -> Ticket {
        self.serial = self.serial.wrapping_add(1);
        let ticket = Arc::new(self.serial);
        self.pending = Some((Arc::downgrade(&ticket), purpose));
        ticket
    }

    fn pending(&mut self) -> Option<&mut LayoutPurpose> {
        self.pending
            .as_mut()
            .filter(|(ticket, _)| ticket.strong_count() > 0)
            .map(|(_, purpose)| purpose)
    }

    /// 清除本次 composition 的点状锚点保留资格。
    pub(super) fn clear_point_anchor(&mut self) {
        self.has_point_anchor = false;
    }
    /// 组合布局优先；若提示查询尚未执行，则复用其 ticket 并改为组合用途。
    fn request_composition(&mut self, visit: u64) -> Option<Ticket> {
        self.retry_indicator = None;
        if let Some(purpose) = self.pending() {
            *purpose = LayoutPurpose::Composition { visit };
            return None;
        }
        Some(self.submit(LayoutPurpose::Composition { visit }))
    }

    /// 新提示替换尚未执行或等待重试的旧提示；组合查询存在时不抢占它。
    fn request_indicator(&mut self, indicator: ModeIndicatorLayout) -> Option<Ticket> {
        self.retry_indicator = None;
        if let Some(purpose) = self.pending() {
            if matches!(purpose, LayoutPurpose::Composition { .. }) {
                return None;
            }
            *purpose = LayoutPurpose::ModeIndicator(indicator);
            return None;
        }
        Some(self.submit(LayoutPurpose::ModeIndicator(indicator)))
    }

    /// 仅由对应 ticket 取走最新用途，过期会话不能消费后续请求。
    fn take(&mut self, ticket: &Ticket) -> Option<LayoutPurpose> {
        self.pending
            .take_if(|(pending, _)| ptr::eq(pending.as_ptr(), Arc::as_ptr(ticket)))
            .map(|(_, purpose)| purpose)
    }

    /// 保存一次仅由下一次 TSF 布局通知唤醒的提示重试。
    fn retry_indicator(&mut self, indicator: ModeIndicatorLayout) {
        if Instant::now() < indicator.expires_at && self.pending().is_none() {
            self.retry_indicator = Some(indicator);
        }
    }

    /// 取出尚未过期的提示重试；过期请求直接丢弃。
    fn take_retry_indicator(&mut self) -> Option<ModeIndicatorLayout> {
        self.retry_indicator
            .take()
            .filter(|indicator| Instant::now() < indicator.expires_at)
    }

    /// 失焦或上下文失效时取消所有提示定位工作，不影响组合布局。
    pub(super) fn cancel_indicator(&mut self) {
        self.retry_indicator = None;
        if self
            .pending
            .as_ref()
            .is_some_and(|(_, purpose)| matches!(purpose, LayoutPurpose::ModeIndicator(_)))
        {
            self.pending = None;
        }
    }
}
impl TextService {
    /// 为当前焦点上下文的活动组合安排异步只读布局查询。
    /// TSF 写锁释放后才执行；调用方可显式请求终止后的最终布局探测。
    pub(super) fn request_composition_layout(&self, state: &Arc<ContextState>) -> Result<()> {
        if !self.activated.load(Ordering::Acquire)
            || self.faulted.load(Ordering::Acquire)
            || *self.lock(&self.focused_context)? != Some(state.id)
            || self.lock(&state.composition)?.is_none()
        {
            return Ok(());
        }
        let visit = state.visit.load(Ordering::Acquire);
        let Some(ticket) = self.lock(&state.layout)?.request_composition(visit) else {
            return Ok(());
        };
        self.request_layout_probe(state, ticket, Purpose::Layout)
    }

    /// 为 Server 明确请求的模式提示安排一次插入点查询。
    ///
    /// 安全、只读、挂起或已经开始组合的上下文不会产生提示；失败只取消本次
    /// 展示，不会隔离输入服务或影响后续按键。
    pub(super) fn request_mode_indicator_layout(
        &self,
        state: &Arc<ContextState>,
        request_id: u64,
    ) -> Result<()> {
        let visit = state.visit.load(Ordering::Acquire);
        // UILess 宿主只允许通过 UIElement 协商显示界面，独立模式提示不参与此协商。
        if self.ui_less.load(Ordering::Acquire)
            || !self.activated.load(Ordering::Acquire)
            || !state.alive.load(Ordering::Acquire)
            || self.faulted.load(Ordering::Acquire)
            || *self.lock(&self.focused_context)? != Some(state.id)
            || self.lock(&state.composition)?.is_some()
            || self.should_bypass_secure_field(state)?
            || !super::key_event::context_is_writable(unsafe { state.context.GetStatus() })
        {
            return Ok(());
        }
        let indicator = ModeIndicatorLayout {
            visit,
            request_id,
            expires_at: Instant::now() + MODE_INDICATOR_LAYOUT_LIFETIME,
        };
        let Some(ticket) = self.lock(&state.layout)?.request_indicator(indicator) else {
            return Ok(());
        };
        let _ = self.request_layout_probe(state, ticket, Purpose::Auxiliary);
        Ok(())
    }

    /// 在布局通知到达时重试一次先前遇到无布局状态的提示查询。
    pub(super) fn retry_mode_indicator_layout(&self, state: &Arc<ContextState>) -> Result<()> {
        if self.lock(&state.composition)?.is_some() {
            self.lock(&state.layout)?.cancel_indicator();
            return Ok(());
        }
        let Some(indicator) = self.lock(&state.layout)?.take_retry_indicator() else {
            return Ok(());
        };
        let Some(ticket) = self
            .lock(&state.layout)?
            .request_indicator(indicator.clone())
        else {
            return Ok(());
        };
        if self
            .request_layout_probe(state, ticket, Purpose::Auxiliary)
            .is_err()
        {
            self.lock(&state.layout)?.retry_indicator(indicator);
        }
        Ok(())
    }

    /// 将已登记 ticket 提交给 TSF 的异步只读编辑会话；失败时撤销该 ticket。
    fn request_layout_probe(
        &self,
        state: &Arc<ContextState>,
        ticket: Ticket,
        purpose: Purpose,
    ) -> Result<()> {
        let Some(tid) = self.client_id()? else {
            return Err(Error::from_hresult(boundary::E_FAIL));
        };
        let permit = edit_session::Permit::acquire(&self.live_sessions, purpose)
            .ok_or_else(|| Error::from_hresult(boundary::E_PENDING))?;
        let probe: ITfEditSession = LayoutProbe {
            state: state.clone(),
            ticket: ticket.clone(),
            generation: Arc::clone(&self.generation),
            requested_generation: self.generation.load(Ordering::Acquire),
            _permit: permit,
            _module: ModuleLease::new(),
        }
        .into();
        // Defer until the write lock is released; retain Terminal's explicit
        // post-composition probe even when no layout callback is delivered.
        let result = unsafe {
            state
                .context
                .RequestEditSession(tid, &probe, TF_ES_ASYNC | TF_ES_READ)
        }
        .and_then(|hr| hr.ok());
        if result.is_err() {
            // 宿主拒绝后仍可能持有 edit session，不能只依赖 `Weak` 失效
            self.lock(&state.layout)?.take(&ticket);
        }
        result
    }
}
#[implement(ITfEditSession, windows_core::imp::IWeakReferenceSource, Agile = false)]
/// 持有布局 ticket 的 TSF 只读会话；回调只发送仍与当前编辑状态相符的结果。
pub(super) struct LayoutProbe {
    /// 持有目标文档上下文，使异步会话可安全读取状态。
    state: Arc<ContextState>,
    /// 本次只读会话在布局调度器中的 ticket 。
    ticket: Ticket,
    /// 服务激活代次；与请求时的值不同时不发送布局结果。
    generation: Arc<AtomicU64>,
    /// 排队时观察到的服务代次。
    requested_generation: u64,
    _permit: edit_session::Permit,
    /// 保持实现 ITfEditSession 的 COM 模块在回调期间加载。
    _module: ModuleLease,
}

boundary::no_weak_reference!(LayoutProbe_Impl);

impl ITfEditSession_Impl for LayoutProbe_Impl {
    /// 使用 TSF 读 cookie 查询当前组合几何，并在发送前复核其有效性。
    /// 暂时无法取得文本几何时静默放弃本次更新，不影响键入。
    fn DoEditSession(&self, ec: TfEditCookie) -> Result<()> {
        boundary::guard(None, || {
            #[cfg(test)]
            let _scope = super::tests::trace::ReadScope::enter(false);
            let Some(purpose) = self
                .state
                .layout
                .try_lock()
                .map_err(|_| Error::from_hresult(boundary::E_FAIL))?
                .take(&self.ticket)
            else {
                return Ok(());
            };
            let visit = match &purpose {
                LayoutPurpose::Composition { visit } => *visit,
                LayoutPurpose::ModeIndicator(indicator) => indicator.visit,
            };
            if !self.state.is_same_visit(visit)
                || self.generation.load(Ordering::Acquire) != self.requested_generation
            {
                return Ok(());
            }
            if let LayoutPurpose::ModeIndicator(indicator) = purpose {
                return self.query_mode_indicator(ec, indicator);
            }
            let Some(composition) = self
                .state
                .composition
                .try_lock()
                .map_err(|_| Error::from_hresult(boundary::E_FAIL))?
                .clone()
            else {
                return Ok(());
            };
            let applied = self.session()?.shown_seq();
            // Query current geometry, not a range captured before queued edits.
            let view = unsafe { self.state.context.GetActiveView()? };
            let range = composition_target_range(&composition, ec)?;
            let mut rect = RECT::default();
            let mut clipped = BOOL(0);
            if unsafe { view.GetTextExt(ec, &range, &mut rect, &mut clipped) }.is_err() {
                // Transient geometry failure must not flood the key/log queue.
                return Ok(());
            }
            // 零高文本无论宽度和裁剪状态，都尝试用可见视图定位。
            let is_origin = rect == RECT::default();
            let mut outside = false;
            let point_document = rect.right >= rect.left
                && rect.top == rect.bottom
                && unsafe { view.GetScreenExt() }.is_ok_and(|area| {
                    if area.right <= area.left || area.bottom <= area.top {
                        return false;
                    }
                    if rect.left < area.left
                        || rect.left >= area.right
                        || rect.top < area.top
                        || rect.top >= area.bottom
                    {
                        // 腾讯文档的视图可能先于文本移动，优先保留已验证的位置。
                        outside = true;
                        rect = RECT {
                            left: area.left,
                            right: area.left,
                            top: area.top,
                            bottom: area.top,
                        };
                    }
                    true
                });
            let mut rect = physical_text_rect(&view, rect);
            if point_document {
                // 在 DPI 转换后补物理像素，计算真实行高。
                const POINT_ANCHOR_HEIGHT_PX: i32 = 1;
                if let Some(bottom) = rect.top.checked_add(POINT_ANCHOR_HEIGHT_PX) {
                    rect.bottom = bottom;
                }
            }
            let is_valid = rect.right >= rect.left && rect.bottom > rect.top;
            if self.generation.load(Ordering::Acquire) != self.requested_generation
                || self.session()?.shown_seq() != applied
                || !self.state.is_same_visit(visit)
                || self
                    .state
                    .composition
                    .try_lock()
                    .map_err(|_| Error::from_hresult(boundary::E_FAIL))?
                    .as_ref()
                    .map(Interface::as_raw)
                    != Some(composition.as_raw())
            {
                return Ok(());
            }
            {
                let mut layout = self
                    .state
                    .layout
                    .try_lock()
                    .map_err(|_| Error::from_hresult(boundary::E_FAIL))?;
                // GetTextExt 等调用可能重入 OnLayoutChange，即使仍在同一视图也要丢弃旧坐标。
                if layout.serial != *self.ticket {
                    return Ok(());
                }
                if outside && !is_origin && layout.has_point_anchor {
                    #[cfg(test)]
                    super::tests::trace::PLACEMENT
                        .set(Some(super::tests::trace::Placement::Retain));
                    return Ok(());
                }
                // 视图左上角只是兜底位置，不能作为已验证的文本位置保留。
                layout.has_point_anchor = point_document && !outside && is_valid;
            }

            #[cfg(test)]
            if is_valid && super::tests::trace::FIRST_TOP.get().is_none() {
                super::tests::trace::FIRST_TOP.set(Some(rect.top));
            }
            let anchor = is_valid.then(|| wire_rect(rect));
            #[cfg(test)]
            {
                use super::tests::trace::{PLACEMENT, Placement};
                PLACEMENT.set(Some(Placement::Publish(
                    anchor.as_ref().map(|r| [r.left, r.top, r.right, r.bottom]),
                )));
            }
            self.session()?.send_layout(Layout {
                applied_seq: applied.0,
                anchor,
                ..Layout::default()
            });
            Ok(())
        })
    }
}

impl LayoutProbe_Impl {
    fn session(&self) -> Result<std::sync::MutexGuard<'_, Session>> {
        self.state
            .session
            .try_lock()
            .map_err(|_| Error::from_hresult(boundary::E_FAIL))
    }

    /// 查询当前选择的活动端；无布局时保留到下一次 `OnLayoutChange` 重试。
    fn query_mode_indicator(&self, ec: TfEditCookie, indicator: ModeIndicatorLayout) -> Result<()> {
        if Instant::now() >= indicator.expires_at
            || self.state.secure_bypass_active.load(Ordering::Acquire)
            || self
                .state
                .composition
                .try_lock()
                .map_err(|_| Error::from_hresult(boundary::E_FAIL))?
                .is_some()
            || !super::key_event::context_is_writable(unsafe { self.state.context.GetStatus() })
        {
            return Ok(());
        }
        let mut selection = TF_SELECTION::default();
        let mut fetched = 0;
        let selected = unsafe {
            let result = self.state.context.GetSelection(
                ec,
                bindings::TF_DEFAULT_SELECTION,
                1,
                &mut selection,
                &mut fetched,
            );
            let selected = std::mem::ManuallyDrop::take(&mut selection.range);
            if result.is_err() || fetched != 1 {
                return Ok(());
            }
            selected
        };
        let Some(range) = selected else {
            return Ok(());
        };
        let anchor = if selection.style.ase == TF_AE_START {
            TF_ANCHOR_START
        } else {
            TF_ANCHOR_END
        };
        if unsafe { range.Collapse(ec, anchor) }.is_err() {
            return Ok(());
        }
        let Ok(view) = (unsafe { self.state.context.GetActiveView() }) else {
            return Ok(());
        };
        let mut rect = RECT::default();
        let mut clipped = BOOL(0);
        if unsafe { view.GetTextExt(ec, &range, &mut rect, &mut clipped) }.is_err() {
            self.state
                .layout
                .try_lock()
                .map_err(|_| Error::from_hresult(boundary::E_FAIL))?
                .retry_indicator(indicator);
            return Ok(());
        }
        let rect = physical_text_rect(&view, rect);
        if Instant::now() >= indicator.expires_at || !self.state.is_same_visit(indicator.visit) {
            return Ok(());
        }
        let is_valid = rect.right >= rect.left && rect.bottom > rect.top;
        let mut session = self.session()?;
        let applied_seq = session.shown_seq().0;
        session.send_layout(Layout {
            applied_seq,
            anchor: is_valid.then(|| wire_rect(rect)),
            mode_indicator_id: Some(indicator.request_id),
            ..Layout::default()
        });
        Ok(())
    }
}

fn wire_rect(rect: RECT) -> Rect {
    Rect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

/// 将文本视图返回的宿主 DPI 坐标转换为渲染端使用的物理屏幕像素。
/// 转换以源视图所属根窗口为准；任一角点转换失败时保留原矩形，避免混用坐标系。
fn physical_text_rect(view: &ITfContextView, rect: RECT) -> RECT {
    unsafe {
        let Ok(window) = view.GetWnd() else {
            return rect;
        };
        if window.0.is_null() {
            return rect;
        }
        let root = GetAncestor(window, GA_ROOT as u32);
        if root.0.is_null() {
            return rect;
        }
        convert_rect(rect, |point| {
            LogicalToPhysicalPointForPerMonitorDPI(Some(root), point).as_bool()
        })
    }
}

/// 同时转换矩形的左上与右下角点，避免产出混合坐标系的矩形。
///
/// 对应 `TsfSystem!BothCorners`：任一角点转换失败时，整体回退为原始 `GetTextExt` 屏幕坐标。
fn convert_rect(rect: RECT, mut convert: impl FnMut(&mut POINT) -> bool) -> RECT {
    // 反向矩形缩放取整后可能变成看似有效的零宽插入符。
    if rect.right < rect.left || rect.bottom < rect.top {
        return rect;
    }
    let mut start = POINT {
        x: rect.left,
        y: rect.top,
    };
    let mut end = POINT {
        x: rect.right,
        y: rect.bottom,
    };
    if !convert(&mut start) || !convert(&mut end) {
        return rect;
    }
    // 缩放取整可能让原本有高度的两个角点落在同一行。
    if rect.bottom > rect.top && end.y == start.y {
        end.y = start.y.saturating_add(1);
    }
    RECT {
        left: start.x,
        top: start.y,
        right: end.x,
        bottom: end.y,
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn both_corners(
            x in any::<i16>(), y in any::<i16>(), width in -1i32..=255, height in -1i32..=255,
            success in any::<[bool; 2]>(), shrink in any::<bool>(),
        ) {
            let (left, top) = (i32::from(x), i32::from(y));
            let right = left + width;
            let bottom = top + height;
            let rect = RECT { left, top, right, bottom };
            let scale = |v: i32| if shrink { v / 2 } else { v * 3 / 2 };
            let mut results = success.into_iter();
            let actual = convert_rect(rect, |p| {
                // 即使失败，API 也可能改写传入的点。
                p.x = scale(p.x);
                p.y = scale(p.y);
                results.next() == Some(true)
            });
            let expected = if success == [true, true] && width >= 0 && height >= 0 {
                [scale(left), scale(top), scale(right), scale(bottom).max(scale(top) + i32::from(height > 0))]
            } else {
                [left, top, right, bottom]
            };
            prop_assert_eq!([actual.left, actual.top, actual.right, actual.bottom], expected);
        }
    }

    #[test]
    fn dpi_rounding_preserves_height_only_for_positive_ranges() {
        for height in [0, 1] {
            let rect = RECT {
                top: 2,
                bottom: 2 + height,
                ..RECT::default()
            };
            let scaled = convert_rect(rect, |p| {
                p.y /= 2;
                true
            });
            assert_eq!((scaled.top, scaled.bottom), (1, 1 + height));
        }
    }

    #[test]
    fn a_probe_released_without_running_does_not_absorb_later_requests() {
        let mut schedule = LayoutSchedule::default();
        let dropped = schedule.request_composition(1);
        assert!(schedule.request_composition(2).is_none());
        drop(dropped);
        assert!(schedule.request_composition(3).is_some());
    }

    #[test]
    fn coalesces_and_old_drop_cannot_cancel_next_probe() {
        let mut schedule = LayoutSchedule::default();
        let first = schedule.request_composition(1).unwrap();
        for _ in 0..1000 {
            assert!(schedule.request_composition(2).is_none());
        }
        assert!(matches!(
            schedule.take(&first),
            Some(LayoutPurpose::Composition { visit: 2 })
        ));
        let second = schedule.request_composition(3).unwrap();
        assert!(schedule.take(&first).is_none());
        assert!(schedule.take(&second).is_some());
    }
}
