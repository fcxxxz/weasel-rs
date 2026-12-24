//! 穷举有界输出队列上的 `Outputs::edit` 状态转移并打印 `TSF_EDIT` 记录，
//! 供 `verification/tsf/check.py` 对照 TLA+ 规约 `TsfIpc!EndEdit` 校验。
extern crate std;

use super::*;
use alloc::{format, string::String, vec::Vec};

impl Preedit for String {
    type Text = Self;

    fn raw(&self) -> Self {
        self.clone()
    }
}

type Queue = Outputs<char, String, String>;

fn snapshot(outputs: &Queue) -> Vec<String> {
    outputs
        .waiting
        .iter()
        .map(|w| match &w.item {
            Item::Text { text, .. } => format!("t{text}"),
            Item::Key(key) => format!("k{key}"),
            Item::Sent { id } => format!("i{}", char::from_u32(u32::from(*id)).unwrap_or_default()),
        })
        .collect()
}

// 递归构造长度不超过 3 的输出队列，并对每种 (shown, preedit) 组合导出一次 edit 转移。
// 用递增字母区分不同的逻辑输入，覆盖单字文本、合并文本、控制键和已补发的队首项。
fn enumerate(q: &mut Queue, id: u8) {
    for before in ["", "y"] {
        for target in ["", "z"] {
            let mut outputs = q.clone();
            outputs.shown = (!before.is_empty()).then(|| String::from(before));
            let preedit = (!target.is_empty()).then(|| String::from(target));
            let edit = outputs.edit(preedit.as_ref());
            if let Some(edit) = &edit {
                assert_eq!(edit.preedit, outputs.shown);
            }
            let written = edit.map(|e| e.text).unwrap_or_default();
            let after = outputs.shown.as_deref().unwrap_or_default();
            std::println!(
                "TSF_EDIT [\"core\",{:?},{before:?},{target:?},{written:?},{:?},{after:?},{target:?}]",
                snapshot(q),
                snapshot(&outputs)
            );
        }
    }
    if q.len() == 3 {
        return;
    }
    let key = char::from(id);
    for item in [
        Item::Text {
            text: String::from(key),
            keeps_shown: false,
        },
        Item::Text {
            text: format!("{key}{}", char::from(id + 1)),
            keeps_shown: false,
        },
        Item::Key(key),
        Item::Sent { id: id.into() },
    ] {
        if !q.is_empty() && matches!(item, Item::Sent { .. }) {
            continue;
        }
        let count = match &item {
            Item::Text { text, .. } => text.len() as u8,
            _ => 1,
        };
        q.push(item, Time::ZERO);
        enumerate(q, id + count);
        q.waiting.pop_back();
    }
}

#[test]
#[ignore = "由 verification/tsf/check.py 收集转移"]
fn export_tsf_edits() {
    enumerate(&mut Queue::default(), b'a');
}
