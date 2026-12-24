//! 封装在 TSF edit session 中读写文本范围（`ITfRange`）与选区的辅助函数。
use super::*;

const TF_CHAR_EMBEDDED: u16 = 0xFFFC;
const REPLACEMENT: u16 = char::REPLACEMENT_CHARACTER as u16;

/// 读取上下文当前的默认选区范围及其样式；若宿主不存在有效选区则返回 `None`。
pub(super) fn selection(
    context: &ITfContext,
    ec: TfEditCookie,
) -> Result<Option<(ITfRange, TF_SELECTIONSTYLE)>> {
    let mut selection = TF_SELECTION::default();
    let mut fetched = 0;
    let result = unsafe {
        context.GetSelection(
            ec,
            bindings::TF_DEFAULT_SELECTION,
            1,
            &mut selection,
            &mut fetched,
        )
    };
    // `GetSelection` 返回的 COM 引用所有权归调用方，无论结果是否报错都需先取出并由 RAII 管理释放
    let range = unsafe { std::mem::ManuallyDrop::take(&mut selection.range) };
    result.ok()?;
    Ok((fetched == 1)
        .then_some(range)
        .flatten()
        .map(|range| (range, selection.style)))
}

pub(super) fn restore_selection(
    context: &ITfContext,
    ec: TfEditCookie,
    range: ITfRange,
    style: TF_SELECTIONSTYLE,
) -> Result<()> {
    let mut selection = TF_SELECTION {
        range: std::mem::ManuallyDrop::new(Some(range)),
        style,
    };
    let result = unsafe { context.SetSelection(ec, 1, &selection) };
    // `TF_SELECTION` 是底层 ABI 结构，必须手动释放其中的 `ManuallyDrop` COM 引用
    unsafe { std::mem::ManuallyDrop::drop(&mut selection.range) };
    result.ok()
}

/// 用 `text` 替换范围内容。
///
/// `ITfRange::SetText` 禁止传入 `TF_CHAR_EMBEDDED`，因此等长替换为 U+FFFD，不影响光标偏移。
pub(super) fn set_range_text(range: &ITfRange, ec: TfEditCookie, text: &str) -> Result<()> {
    let text: Vec<u16> = text
        .encode_utf16()
        .map(|unit| match unit {
            TF_CHAR_EMBEDDED => REPLACEMENT,
            unit => unit,
        })
        .collect();
    let length = i32::try_from(text.len()).map_err(|_| Error::from_hresult(boundary::E_FAIL))?;
    // 按 TSF API 约定，写入空字符串时传入空指针
    let start = if text.is_empty() {
        ptr::null()
    } else {
        text.as_ptr()
    };
    unsafe { range.SetText(ec, 0, start, length) }.ok()
}

/// 将当前插入点定位到距离 `range` 起点偏移 `cursor` 个 UTF-16 code unit 的位置。
///
/// 宿主截短文字或遇到 region 边界导致无法到达 `cursor` 时，将插入点停在 `range` 末尾，避免越过 composition。
pub(super) fn set_selection(
    context: &ITfContext,
    ec: TfEditCookie,
    range: &ITfRange,
    cursor: usize,
) -> Result<()> {
    let mut caret = unsafe { range.Clone()? };
    unsafe { caret.Collapse(ec, TF_ANCHOR_START) }.ok()?;
    let cursor = i32::try_from(cursor).map_err(|_| Error::from_hresult(boundary::E_FAIL))?;
    let mut moved = 0;
    let mut halt = bindings::TF_HALTCOND {
        pHaltRange: std::mem::ManuallyDrop::new(Some(range.clone())),
        aHaltPos: TF_ANCHOR_END,
        dwFlags: 0,
    };
    let shifted = unsafe { caret.ShiftStart(ec, cursor, &mut moved, &halt) };
    unsafe { std::mem::ManuallyDrop::drop(&mut halt.pHaltRange) };
    shifted.ok()?;
    if moved == cursor {
        unsafe { caret.Collapse(ec, TF_ANCHOR_START) }.ok()?;
    } else {
        caret = unsafe { range.Clone()? };
        collapse_end(&caret, ec)?;
    }
    let style = TF_SELECTIONSTYLE {
        ase: TF_AE_NONE,
        fInterimChar: BOOL(0),
    };
    restore_selection(context, ec, caret, style)
}

pub(super) fn collapse_end(range: &ITfRange, ec: TfEditCookie) -> Result<()> {
    unsafe { range.Collapse(ec, TF_ANCHOR_END) }.ok()
}
