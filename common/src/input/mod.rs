//! v2 输入协议的消息类型，以及 `ipc-core` 协议类型与 protobuf 消息之间的转换。
//!
//! 对端可能运行不同版本或发送格式异常的数据。无法识别的字段和变体会在这里映射为显式
//! 的类型变体（如 `Unknown`），交由调用方决定如何响应或忽略，而不会直接视为连接错误。

mod from_tip;
mod to_tip;

pub use from_tip::{FromTip, Sender, detach, diagnostic, layout};
pub use to_tip::{FromServer, candidate_action, rejected};

use std::fmt;

use weasel_ipc_core::message as core;

pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/weasel.input.v2.rs"));
}

/// 当前实现的 v2 输入协议版本号。
pub const VERSION: u32 = 2;

/// 候选窗及其显隐回报共用的租期。
pub const CANDIDATE_LEASE_MS: u32 = 3000;

/// 各进程共用的启动后毫秒数，消息排队不延长租约。
pub fn uptime_ms() -> u64 {
    unsafe { crate::bindings::GetTickCount64() }
}

pub type ToServer = core::ToServer<SessionId, Action, Mode>;
pub type ToTip = core::ToTip<SessionId, Output, Composition, Mode>;
pub type Snapshot = core::Snapshot<SessionId, Composition, Mode>;

/// 返回 v2 输入协议使用的独立 Named Pipe 名称；旧版 TIP 仍连接 [`crate::rpc::default_pipe_name`]。
pub fn pipe_name() -> std::io::Result<String> {
    crate::windows_security::RuntimeIdentity::current()?.pipe_name("input")
}

const ID_LENGTH: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionId(pub [u8; ID_LENGTH]);

/// 单个 TIP 实例的唯一标识，在重连和会话切换后保持不变。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TipId(pub [u8; ID_LENGTH]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// 由 Rime 方案转换按键，不限于中文；对应 `TF_CONVERSIONMODE_NATIVE`。
    Native,
    Ascii,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Key(proto::Key),
    Candidate(proto::CandidateAction),
    SetMode(Mode),
    /// 无法识别的输入动作。Server 应回复未处理（`handled = false`），不能直接忽略或断开连接，
    /// 否则 TIP 会持续等待响应或反复重发。
    Unknown,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Output {
    pub handled: bool,
    pub commit: String,
    /// 当前的 composition 状态；为 `None` 表示当前没有活跃的 composition。
    pub composition: Option<Composition>,
    /// 当前页候选列表，无候选时为空。
    pub candidates: proto::CandidatePage,
    pub open_emoji_panel: bool,
    pub mode_indicator: Option<u64>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Composition {
    pub preedit: String,
    pub cursor_utf16: u32,
    pub raw_input: String,
    /// preedit 由 Renderer 显示时的实际内容，此时 `preedit` 为空。
    pub renderer_preedit: Option<proto::RendererPreedit>,
}

impl Mode {
    pub fn from_ascii(ascii_mode: bool) -> Self {
        if ascii_mode {
            Self::Ascii
        } else {
            Self::Native
        }
    }

    pub fn is_ascii(self) -> bool {
        self == Self::Ascii
    }
}

impl SessionId {
    pub fn random() -> std::io::Result<Self> {
        random_id().map(Self)
    }

    fn from_wire(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }
}

impl TipId {
    pub fn random() -> std::io::Result<Self> {
        random_id().map(Self)
    }

    fn from_wire(bytes: &[u8]) -> Option<Self> {
        bytes.try_into().ok().map(Self)
    }
}

fn random_id() -> std::io::Result<[u8; ID_LENGTH]> {
    // SAFETY: `CoCreateGuid` 无额外前置条件，仅向本地返回的 GUID 写入随机值。
    let guid = unsafe { crate::bindings::CoCreateGuid() }.map_err(std::io::Error::other)?;
    Ok(guid.to_u128().to_ne_bytes())
}

// 手动实现 `Debug`，避免在日志中输出用户输入文本和按键内容。

impl fmt::Debug for Output {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Output")
            .field("handled", &self.handled)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for Composition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Composition").finish_non_exhaustive()
    }
}

impl fmt::Debug for proto::Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Key")
            .field("released", &self.released)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for proto::Update {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Update")
            .field("seq", &self.seq)
            .field("cancel_seq", &self.cancel_seq)
            .field("handled", &self.handled)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for proto::CandidatePage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CandidatePage").finish_non_exhaustive()
    }
}

impl fmt::Debug for proto::RendererPreedit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RendererPreedit").finish_non_exhaustive()
    }
}

impl fmt::Debug for proto::Composition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Composition").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
