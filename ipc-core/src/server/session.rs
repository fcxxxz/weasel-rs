//! 单个输入会话状态机：保证每条输入仅交给引擎处理一次，并将结果缓存至 TIP 确认。
//!
//! 会话生命周期独立于单条连接，断线后可被新连接续接。所有方法都在引擎线程上按收包顺序调用。

use alloc::{collections::VecDeque, vec::Vec};

use crate::message::{Input, Outcome, Position, Progress, Seq, Update, WINDOW};

/// 单个会话持有的输入法引擎抽象。
pub trait Engine {
    type Action;
    type Mode;
    type Output;
    type Composition;

    /// 判断是否为按键释放。
    fn is_release(action: &Self::Action) -> bool;
    /// 清空当前的组合状态与按键按下状态（所有按键均视为已释放）。
    ///
    /// 重置过程中产生的任何文本输出均直接丢弃。
    fn reset(&mut self);
    fn mode(&self) -> Self::Mode;
    fn set_mode(&mut self, mode: Self::Mode);
    /// 返回最近一次处理结果中的 `composition` 快照，不能按当前状态重新计算；调用 [`Self::reset`] 后应为 `None`。
    fn composition(&self) -> Option<Self::Composition>;
    fn process(&mut self, action: Self::Action) -> Reaction<Self::Output>;
}

/// 引擎处理单条输入后的返回值。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reaction<Output> {
    pub output: Output,
    /// 候选列表内容发生变化，或进入、退出了组合状态。
    pub candidates_changed: bool,
}

#[derive(Debug)]
pub struct Session<Output> {
    /// 引擎已处理的最后一个输入序号。
    last: Seq,
    cancel: Seq,
    candidates: Seq,
    /// 已处理但 TIP 尚未确认的结果缓存，按 `seq` 严格递增。
    unacked: VecDeque<Unacked<Output>>,
}

#[derive(Debug)]
struct Unacked<Output> {
    seq: Seq,
    outcome: Outcome<Output>,
}

impl<Output: Clone> Session<Output> {
    /// 创建新会话；`mode` 为 `None` 时沿用引擎默认模式。
    pub fn new<Ime: Engine<Output = Output>>(
        engine: &mut Ime,
        progress: Progress,
        mode: Option<Ime::Mode>,
    ) -> Self {
        if let Some(mode) = mode {
            engine.set_mode(mode);
        }
        Self {
            last: progress.cancel,
            cancel: progress.cancel,
            candidates: Seq::default(),
            unacked: VecDeque::new(),
        }
    }

    /// TIP 断线重连并恢复会话时调用，推进取消水位并返回所有尚未被 TIP 确认的 `Update`。
    pub fn resume<Ime: Engine<Output = Output>>(
        &mut self,
        engine: &mut Ime,
        progress: Progress,
    ) -> Vec<Update<Output, Ime::Mode>> {
        self.advance(engine, progress);
        self.unacked
            .iter()
            .map(|unacked| self.update(engine, unacked.seq, Some(unacked.outcome.clone())))
            .collect()
    }

    /// 返回当前候选列表的版本序号；处于组合状态时该值一定大于取消水位。
    pub fn candidates(&self) -> Seq {
        self.candidates
    }

    pub fn position<Ime: Engine>(&self, engine: &Ime) -> Position<Ime::Mode> {
        Position {
            cancel: self.cancel,
            last: self.last,
            mode: engine.mode(),
        }
    }

    /// 处理单条输入。若该 `seq` 已经被引擎处理过则返回 `None`（其结果会在重连恢复时由 [`Self::resume`] 补发）。
    pub fn input<Ime: Engine<Output = Output>>(
        &mut self,
        engine: &mut Ime,
        input: Input<Ime::Action>,
    ) -> Option<Update<Output, Ime::Mode>> {
        self.advance(engine, input.progress);
        if input.seq <= self.last {
            return None;
        }

        self.last = input.seq;
        // 取消时 reset 已释放仍按下的键，跳过后续已取消的释放以免重复触发
        if input.seq <= input.progress.cancel && Ime::is_release(&input.action) {
            return Some(self.update(engine, input.seq, None));
        }

        let reaction = engine.process(input.action);
        if reaction.candidates_changed {
            self.candidates = input.seq;
        }

        if input.seq <= self.cancel {
            // 已取消的输入仅用于同步中英文等开关状态，处理后立即重置组合状态
            engine.reset();
            return Some(self.update(engine, input.seq, None));
        }
        let outcome = Outcome {
            output: reaction.output,
            candidates: self.candidates,
        };
        // 正常 TIP 不会超出 WINDOW 上限，此处仅用于防止异常对端导致队列无限增长
        if self.unacked.len() == WINDOW {
            self.unacked.pop_front();
        }
        self.unacked.push_back(Unacked {
            seq: input.seq,
            outcome: outcome.clone(),
        });
        Some(self.update(engine, input.seq, Some(outcome)))
    }

    pub fn sync<Ime: Engine>(
        &mut self,
        engine: &mut Ime,
        progress: Progress,
    ) -> Position<Ime::Mode> {
        self.advance(engine, progress);
        self.position(engine)
    }

    fn update<Ime: Engine>(
        &self,
        engine: &Ime,
        seq: Seq,
        result: Option<Outcome<Output>>,
    ) -> Update<Output, Ime::Mode> {
        Update {
            seq,
            cancel: self.cancel,
            result,
            mode: engine.mode(),
        }
    }

    fn advance(&mut self, engine: &mut impl Engine, progress: Progress) {
        if progress.cancel > self.cancel {
            self.cancel = progress.cancel;
            engine.reset();
        }
        let confirmed = progress.applied.max(self.cancel);
        self.unacked.retain(|update| update.seq > confirmed);
    }
}
