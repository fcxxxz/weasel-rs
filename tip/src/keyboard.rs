//! 在前台 TSF 输入线程上解析键盘事件，并通过 `SendInput` 补发按键或触发系统表情面板。
//!
//! 键盘布局翻译必须在输入线程上执行，以便读取正确的线程键盘状态与当前布局。
//! 所有由本服务注入的按键都会写入自定义标记，防止它们再次进入 TIP 时被误认为真实用户输入。
use weasel_common::input::{Action, proto};
use weasel_ipc_core::keyboard::{self, KeyKind};

use crate::bindings::{
    GetKeyboardLayout, GetMessageExtraInfo, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, ToUnicodeEx, VK_CAPITAL, VK_CONTROL, VK_LWIN, VK_MENU,
    VK_OEM_PERIOD, VK_RWIN, VK_SHIFT,
};

/// `dwExtraInfo` 注入标记的高位标识来源为本服务，低 16 位保存补发按键的序号。
const TAG: usize = 0x5752_0000;
const TAG_MASK: usize = !0xffff;
/// 无需逐个追踪的注入按键编号，用于表情面板快捷键及补发控制键时临时调整的修饰键。
const UNNUMBERED: u16 = 0;

const EXTENDED: i64 = 1 << 24;
pub(crate) const REPEATED: i64 = 1 << 30;
const SCAN_CODE_SHIFT: u32 = 16;

const SHIFT_MASK: i32 = 1;
const LOCK_MASK: i32 = 1 << 1;
const CONTROL_MASK: i32 = 1 << 2;
const ALT_MASK: i32 = 1 << 3;

/// X11 协议中表示无对应字符或功能的键码（`XK_VoidSymbol`）。
const VOID_SYMBOL: i32 = 0xff_ffff;

/// 物理按键标识：抬起时的虚拟键码可能因修饰键变化而与按下时不同，扫描码则保持一致。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Code {
    Scan {
        code: u8,
        extended: bool,
    },
    /// 由软件模拟注入的按键可能不携带硬件扫描码，此时退化为使用虚拟键码区分。
    Virtual(u32),
}

#[derive(Clone, Copy)]
pub(crate) struct Key {
    pub code: Code,
    virtual_key: u32,
    kind: KeyKind,
    repeated: bool,
    character: Option<char>,
    event: proto::Key,
}

impl keyboard::Key for Key {
    type Code = Code;
    type Text = String;

    fn code(&self) -> Code {
        self.code
    }

    fn kind(&self) -> KeyKind {
        self.kind
    }

    fn is_repeat(&self) -> bool {
        self.repeated
    }

    fn text(&self) -> String {
        self.character.map_or_else(String::new, String::from)
    }
}

impl From<Key> for Action {
    fn from(key: Key) -> Self {
        Self::Key(key.event)
    }
}

impl Key {
    /// 解析 TSF 按键回调传入的按键参数，生成状态机与协议所需的 [`Key`]。
    ///
    /// 无法映射到单个可见字符的按键（例如死键）归类为控制键，保证其顺序不会越过尚未写入宿主的文本。
    pub fn read(virtual_key: u32, lparam: i64, released: bool) -> Self {
        let state = system::keyboard_state();
        let is_down = |key: i32| state[key as usize] & 0x80 != 0;
        let mut modifiers = 0;
        for (is_set, mask) in [
            (is_down(VK_SHIFT), SHIFT_MASK),
            (state[VK_CAPITAL as usize] & 1 != 0, LOCK_MASK),
            (is_down(VK_CONTROL), CONTROL_MASK),
            (is_down(VK_MENU), ALT_MASK),
        ] {
            if is_set {
                modifiers |= mask;
            }
        }
        if virtual_key == VK_CAPITAL as u32 && !released {
            modifiers ^= LOCK_MASK;
        }

        let special = special_key(virtual_key, lparam);
        let character = match special {
            Some(keysym) => keypad_character(keysym),
            None => translate(virtual_key, lparam, state),
        };
        let kind = match character {
            _ if in_combo(&state) => KeyKind::Combo,
            Some(character) if character.is_ascii_alphabetic() => KeyKind::Letter,
            Some(character) if !character.is_control() => KeyKind::Pick,
            _ => KeyKind::Control,
        };
        let scan_code = (lparam >> SCAN_CODE_SHIFT) as u8;
        Self {
            code: match scan_code {
                0 => Code::Virtual(virtual_key),
                code => Code::Scan {
                    code,
                    extended: lparam & EXTENDED != 0,
                },
            },
            virtual_key,
            kind,
            repeated: !released && lparam & REPEATED != 0,
            character,
            event: proto::Key {
                keycode: special
                    .or(character.map(|character| character as i32))
                    .unwrap_or(VOID_SYMBOL),
                modifiers,
                released,
                is_private: false,
            },
        }
    }

    /// 标记该按键是否来自要求不记录输入内容的输入框。
    pub fn with_privacy(mut self, is_private: bool) -> Self {
        self.event.is_private = is_private;
        self
    }

    /// 判断该按键是否为单独按下的修饰键（Shift、Ctrl、Alt、CapsLock、Win 等）。
    pub fn is_modifier(&self) -> bool {
        matches!(self.event.keycode, 0xffe1..=0xffee)
    }
}

// ---------------------------------------------------------------- 按键注入

/// 标识经由 `SendInput` 注入后再次进入 TIP 回调的按键类别。
pub(crate) enum Injected {
    /// 未编号的注入按键，直接放行给宿主处理。
    Unnumbered,
    Replayed(u16),
}

/// 检查当前 Win32 线程消息是否由本服务通过 `SendInput` 注入。
pub(crate) fn injected() -> Option<Injected> {
    let tag = unsafe { GetMessageExtraInfo() }.0 as usize;
    if tag & TAG_MASK != TAG {
        return None;
    }
    Some(match (tag & !TAG_MASK) as u16 {
        UNNUMBERED => Injected::Unnumbered,
        id => Injected::Replayed(id),
    })
}

/// 检查当前时刻补发按键是否会与用户按住的 Alt 或 Win 键意外构成系统快捷键（例如 Alt+F4）。
///
/// 由于单独抬起 Alt 或 Win 键本身会触发菜单栏或开始菜单，不能在补发期间临时释放它们。
pub(crate) fn would_become_combo() -> bool {
    [VK_MENU, VK_LWIN, VK_RWIN].into_iter().any(system::is_held)
}

fn in_combo(state: &[u8; 256]) -> bool {
    [VK_CONTROL, VK_MENU, VK_LWIN, VK_RWIN]
        .into_iter()
        .any(|key| state[key as usize] & 0x80 != 0)
}

/// 检查补发按键送达时，当前消息对应的线程键盘状态是否按下了 Ctrl/Alt/Win（区别于注入前按物理按键状态的预检）。
pub(crate) fn replay_is_combo() -> bool {
    in_combo(&system::keyboard_state())
}

/// 通过 `SendInput` 补发一个控制键，并在发送前后将 Shift 与 Ctrl 的状态临时恢复为用户最初按下该键时的状态。
pub(crate) fn replay(key: &Key, id: u16) {
    let mut before = Vec::new();
    let mut after = Vec::new();
    for (modifier, mask) in [(VK_SHIFT, SHIFT_MASK), (VK_CONTROL, CONTROL_MASK)] {
        let is_down = system::is_held(modifier);
        let was_down = key.event.modifiers & mask != 0;
        if is_down != was_down {
            before.push(input(modifier as u16, 0, is_down, UNNUMBERED));
            after.push(input(modifier as u16, 0, was_down, UNNUMBERED));
        }
    }
    let (scan_code, extended) = match key.code {
        Code::Scan { code, extended } => (code, extended),
        Code::Virtual(_) => (0, false),
    };
    let mut inputs = before;
    for released in [false, true] {
        let mut input = input(key.virtual_key as u16, scan_code.into(), released, id);
        if extended {
            // SAFETY: `input` 由 `input()` 构造，其联合体字段始终为键盘输入（`ki`）。
            unsafe { input.Anonymous.ki.dwFlags |= KEYEVENTF_EXTENDEDKEY as u32 };
        }
        inputs.push(input);
    }
    inputs.append(&mut after);
    system::send(&inputs);
}

/// 为用户显式请求打开 Windows 表情面板，即注入 Win+句点。
pub(crate) fn open_emoji_panel() {
    system::send(&[
        input(VK_LWIN as u16, 0, false, UNNUMBERED),
        input(VK_OEM_PERIOD as u16, 0, false, UNNUMBERED),
        input(VK_OEM_PERIOD as u16, 0, true, UNNUMBERED),
        input(VK_LWIN as u16, 0, true, UNNUMBERED),
    ]);
}

fn input(virtual_key: u16, scan_code: u16, released: bool, id: u16) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD as u32,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: virtual_key,
                wScan: scan_code,
                dwFlags: if released { KEYEVENTF_KEYUP as u32 } else { 0 },
                dwExtraInfo: TAG | usize::from(id),
                ..Default::default()
            },
        },
    }
}

#[cfg(not(test))]
mod system {
    use super::*;
    use crate::bindings::{GetAsyncKeyState, GetKeyboardState, SendInput};
    use std::io::Write;

    /// 读取当前输入消息对应的键盘状态；读取失败时退化为全 0（视作无键按下）。
    pub fn keyboard_state() -> [u8; 256] {
        let mut state = [0; 256];
        let _ = unsafe { GetKeyboardState(state.as_mut_ptr()) };
        state
    }

    /// 查询指定虚拟键当前是否处于物理按下状态。
    pub fn is_held(virtual_key: i32) -> bool {
        unsafe { GetAsyncKeyState(virtual_key) < 0 }
    }

    /// 调用 `SendInput` 注入按键序列；若系统拒绝或部分发送失败，等待中的补发按键会在超时后由状态机放弃。
    pub fn send(inputs: &[INPUT]) {
        let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
        if sent as usize != inputs.len() {
            let _ = writeln!(
                std::io::stderr(),
                "weasel-tip: key injection incomplete: {sent}/{}",
                inputs.len()
            );
        }
    }
}

/// 测试环境下的键盘 I/O 替身：不读取真实物理键盘，也不向系统窗口发送真实按键，避免干扰正在操作电脑的用户。
#[cfg(test)]
pub(crate) mod system {
    use super::*;
    use std::cell::{Cell, RefCell};

    pub(crate) struct Sent {
        pub virtual_key: u16,
        pub released: bool,
        pub extra_info: usize,
    }

    thread_local! {
        static SENT: RefCell<Vec<Sent>> = const { RefCell::new(Vec::new()) };
        static HELD: Cell<Option<i32>> = const { Cell::new(None) };
    }

    pub fn keyboard_state() -> [u8; 256] {
        let mut state = [0; 256];
        if let Some(key) = HELD.get() {
            state[key as usize] = 0x80;
        }
        state
    }

    pub fn is_held(virtual_key: i32) -> bool {
        HELD.get() == Some(virtual_key)
    }

    pub(crate) fn hold(virtual_key: Option<i32>) {
        HELD.set(virtual_key);
    }

    pub fn send(inputs: &[INPUT]) {
        let inputs = inputs.iter().map(|input| {
            // SAFETY: 本模块构造的所有 `INPUT` 均初始化了 `ki`（键盘输入）字段。
            let input = unsafe { input.Anonymous.ki };
            Sent {
                virtual_key: input.wVk,
                released: input.dwFlags & KEYEVENTF_KEYUP as u32 != 0,
                extra_info: input.dwExtraInfo,
            }
        });
        SENT.with_borrow_mut(|sent| sent.extend(inputs));
    }

    pub(crate) fn take_sent() -> Vec<Sent> {
        SENT.take()
    }
}

// ---------------------------------------------------------------- 键值

/// 按当前线程的键盘布局将按键翻译为 Unicode 字符，翻译时清除 Ctrl 与 Alt 状态以避免生成控制字符。
fn translate(virtual_key: u32, lparam: i64, mut state: [u8; 256]) -> Option<char> {
    /// 标志位：调用 `ToUnicodeEx` 时不改变系统键盘的死键状态（Windows 10 1607 起支持）。
    const KEEP_KEYBOARD_STATE: u32 = 4;
    // Ctrl、左右 Ctrl、Alt、左右 Alt
    for index in [0x11, 0xa2, 0xa3, 0x12, 0xa4, 0xa5] {
        state[index] = 0;
    }
    let mut text = [0u16; 8];
    let count = unsafe {
        ToUnicodeEx(
            virtual_key,
            ((lparam >> SCAN_CODE_SHIFT) & 0xff) as u32,
            state.as_ptr(),
            windows_core::PWSTR(text.as_mut_ptr()),
            text.len() as i32,
            KEEP_KEYBOARD_STATE,
            Some(GetKeyboardLayout(0)),
        )
    };
    decode_character(&text, count)
}

/// 将小键盘运算键与数字键对应的 X11 keysym 转换为 ASCII 字符。
fn keypad_character(keysym: i32) -> Option<char> {
    const FIRST: i32 = 0xffaa;
    const CHARACTERS: &[u8] = b"*+,-./0123456789";
    let index = usize::try_from(keysym - FIRST).ok()?;
    CHARACTERS.get(index).map(|&character| character.into())
}

/// 将 Windows 特殊虚拟键和扩展键编码映射为协议使用的 X11 keysym 值。
fn special_key(vk: u32, lparam: i64) -> Option<i32> {
    let extended = lparam & (1 << 24) != 0;
    match vk {
        0x08 => Some(0xff08),
        0x09 => Some(0xff09),
        0x0d => Some(if extended { 0xff8d } else { 0xff0d }),
        0x1b => Some(0xff1b),
        0x21 => Some(0xff55),
        0x22 => Some(0xff56),
        0x23 => Some(0xff57),
        0x24 => Some(0xff50),
        0x25..=0x28 => Some(0xff51 + (vk - 0x25) as i32),
        0x2d => Some(0xff63),
        0x2e => Some(0xffff),
        0x10 => Some(if (lparam >> 16) & 0xff == 0x36 {
            0xffe2
        } else {
            0xffe1
        }),
        0x11 => Some(if extended { 0xffe4 } else { 0xffe3 }),
        0x12 => Some(if extended { 0xffea } else { 0xffe9 }),
        0x14 => Some(0xffe5),
        0x5b => Some(0xffeb),
        0x5c => Some(0xffec),
        0xa0..=0xa5 => Some([0xffe1, 0xffe2, 0xffe3, 0xffe4, 0xffe9, 0xffea][(vk - 0xa0) as usize]),
        0x60..=0x69 => Some(0xffb0 + (vk - 0x60) as i32),
        0x6a..=0x6f => Some(0xffaa + (vk - 0x6a) as i32),
        0x70..=0x87 => Some(0xffbe + (vk - 0x70) as i32),
        _ => None,
    }
}

/// 仅接受恰好一个 Unicode 标量的 UTF-16 输出；拒绝死键状态和多字符结果。
fn decode_character(text: &[u16], count: i32) -> Option<char> {
    if count <= 0 {
        return None;
    }
    let decoded = String::from_utf16(text.get(..count as usize)?).ok()?;
    let mut chars = decoded.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some(ch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn punctuation_uses_layout_output() {
        assert_eq!(special_key(0xbf, 0), None);
        assert_eq!(decode_character(&[b'/' as u16], 1), Some('/'));
        assert_eq!(special_key(0x6f, 0).and_then(keypad_character), Some('/'));
        assert_eq!(special_key(0x60, 0).and_then(keypad_character), Some('0'));
        assert_eq!(special_key(0x0d, 0).and_then(keypad_character), None);
    }

    #[test]
    fn dead_keys_and_multi_character_output_are_not_truncated() {
        assert_eq!(decode_character(&[0x00b4], -1), None);
        assert_eq!(decode_character(&[65, 66], 2), None);
        assert_eq!(decode_character(&[0xd83d, 0xde00], 2), Some('😀'));
        assert_eq!(special_key(0x0d, 1 << 24), Some(0xff8d));
    }
}
