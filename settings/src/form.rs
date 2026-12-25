//! 将配置 schema 与覆盖文档转换为框架无关的表单字段，并处理字段路径读写和值解析。
//! 常见类型使用有限控件；复杂联合类型和字典保留 JSON 编辑入口。
use crate::{catalog::Section, config::Document};
use serde_json::Value;
use weasel_common::settings::merge;

/// 每行共用的描述和继承值。当前覆盖由 Document 持有，未通过解析的草稿留在控件中。
pub struct Entry {
    pub path: Vec<String>,
    pub title: String,
    pub key: String,
    pub description: String,
    pub inherited: Value,
    pub field: Field,
}

pub enum Field {
    Boolean,
    Choice(Vec<Choice>),
    NumberChoice {
        presets: Vec<Choice>,
        custom_default: f64,
    },
    Text,
    Directory,
    Json {
        multiline: bool,
    },
    Color {
        allow_system: bool,
        adaptive: bool,
    },
}

pub struct Choice {
    pub label: String,
    pub value: Value,
}

/// 沿对象键逐层读取值；路径任一层不存在或不是对象时返回 `None`。
pub fn at<'a>(value: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter()
        .try_fold(value, |node, key| node.as_object()?.get(key))
}
/// 在 JSON 树中设置或删除路径值；空路径代表替换根节点，删除空根时重置为空对象。
///
/// 删除不存在的中间分支是幂等的；写入时会为缺失的中间键创建对象。若经过的节点
/// 不是对象则返回错误，不会将该节点强制转换。
pub fn assign(root: &mut Value, path: &[String], value: Option<Value>) -> Result<(), String> {
    if path.is_empty() {
        *root = value.unwrap_or_else(|| serde_json::json!({}));
        return Ok(());
    }
    let mut node = root;
    for key in &path[..path.len() - 1] {
        let object = node
            .as_object_mut()
            .ok_or("父级配置不是对象，请先修复 JSON")?;
        if !object.contains_key(key) && value.is_none() {
            return Ok(());
        }
        node = object
            .entry(key.clone())
            .or_insert_with(|| serde_json::json!({}));
    }
    let object = node
        .as_object_mut()
        .ok_or("父级配置不是对象，请先修复 JSON")?;
    let key = &path[path.len() - 1];
    if let Some(value) = value {
        object.insert(key.clone(), value);
    } else {
        object.remove(key);
    }
    Ok(())
}
/// 按默认值、安装配置、当前覆盖的顺序合并 section，得到最终生效值。
pub fn effective(section: &Section, doc: &Document) -> Value {
    let mut value = section.metadata.defaults.clone();
    if let Some(base) = at(&doc.base, &section.mount) {
        merge(&mut value, base.clone());
    }
    if let Some(patch) = at(&doc.patch, &section.mount) {
        merge(&mut value, patch.clone());
    }
    value
}
/// 将字符串值原样显示，其他 JSON 值使用紧凑 JSON 表示。
pub fn display(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| value.to_string())
}
/// 根据 section 的 rich schema 生成可编辑字段；仅从 patch 判断覆盖状态，base 作为继承值。
///
/// schema 引用、字段深度和字段总数均受限；无效引用或超限时返回错误。
pub fn fields(section: &Section, doc: &Document) -> Result<Vec<Entry>, String> {
    let mut base = section.metadata.defaults.clone();
    if let Some(value) = at(&doc.base, &section.mount) {
        merge(&mut base, value.clone());
    }
    let mut out = Vec::new();
    collect(
        &section.metadata.richschema["schema"],
        &section.metadata,
        &section.metadata.richschema["ui"],
        &section.mount,
        &[],
        &base,
        &doc.patch,
        &mut out,
        0,
    )?;
    Ok(out)
}
/// 递归展开 schema 对象并生成叶字段，同时应用 UI 注解和挂载路径。
///
/// 隐藏字段会跳过；对象属性按注解顺序稳定排序。递归深度超过 16 或累计字段达到
/// 256 时失败，以限制元数据驱动的工作量。当前覆盖值不符合枚举约束时仍保留为可见原值。
fn collect(
    schema: &Value,
    metadata: &crate::metadata::Metadata,
    ui: &Value,
    mount: &[String],
    local: &[String],
    base: &Value,
    patch: &Value,
    out: &mut Vec<Entry>,
    depth: usize,
) -> Result<(), String> {
    if depth > 16 || out.len() >= 256 {
        return Err("表单深度或字段数量超限".into());
    }
    let original_schema = schema;
    let resolved = resolve(schema, &metadata.richschema["schema"], 0)?;
    let schema = &resolved;
    let annotation = &ui["fields"][pointer(local)];
    if annotation["hidden"] == true {
        return Ok(());
    }
    if let Some(properties) = schema["properties"]
        .as_object()
        .filter(|_| annotation["widget"] != "color")
    {
        let mut entries: Vec<_> = properties.iter().collect();
        entries.sort_by_key(|(key, _)| {
            let mut path = local.to_vec();
            path.push((*key).clone());
            ui["fields"][pointer(&path)]["order"].as_i64().unwrap_or(0)
        });
        for (key, child) in entries {
            if key == "$schema" {
                continue;
            }
            let mut next = local.to_vec();
            next.push(key.clone());
            collect(
                child,
                metadata,
                ui,
                mount,
                &next,
                base,
                patch,
                out,
                depth + 1,
            )?;
        }
        return Ok(());
    }
    let mut path = mount.to_vec();
    path.extend_from_slice(local);
    let field = Field::from_schema(
        schema,
        original_schema,
        annotation,
        metadata,
        at(patch, &path),
    )?;
    let key = if local.is_empty() {
        "config".into()
    } else {
        local.join(".")
    };
    let title = annotation["title"]
        .as_str()
        .or_else(|| schema["title"].as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if local.is_empty() {
                "配置（JSON）".into()
            } else {
                local.join(" / ")
            }
        });
    let mut description = schema["description"].as_str().unwrap_or("").to_owned();
    if matches!(field, Field::Json { .. }) {
        description.push_str("（JSON 值）");
    }
    out.push(Entry {
        path,
        title,
        key,
        description,
        inherited: at(base, local).cloned().unwrap_or(Value::Null),
        field,
    });
    Ok(())
}

/// 将本地字段路径编码为 JSON Pointer 片段序列，转义键中的 `~` 与 `/`。
fn pointer(path: &[String]) -> String {
    path.iter()
        .map(|s| format!("/{}", s.replace('~', "~0").replace('/', "~1")))
        .collect()
}
impl Field {
    fn from_schema(
        schema: &Value,
        original_schema: &Value,
        annotation: &Value,
        metadata: &crate::metadata::Metadata,
        current: Option<&Value>,
    ) -> Result<Self, String> {
        if annotation["widget"] == "color" {
            return Ok(Self::Color {
                allow_system: metadata.accepts(original_schema, &serde_json::json!("system"))?,
                adaptive: metadata.accepts(
                    original_schema,
                    &serde_json::json!({"light":"#112233", "dark":"#445566"}),
                )?,
            });
        }
        let choices = |values: &[Value]| -> Vec<Choice> {
            values
                .iter()
                .enumerate()
                .map(|(i, value)| Choice {
                    label: annotation["choices"][i]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| display(value)),
                    value: value.clone(),
                })
                .collect()
        };
        let branches = schema["oneOf"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|branch| resolve(branch, &metadata.richschema["schema"], 0))
            .collect::<Result<Vec<_>, _>>()?;
        if branches.len() == 2
            && let Some(presets) = branches.iter().find_map(|branch| branch["enum"].as_array())
            && branches
                .iter()
                .any(|branch| branch["type"] == "number" || branch["type"] == "integer")
        {
            let custom_default = annotation["customDefault"]
                .as_f64()
                .or_else(|| {
                    branches
                        .iter()
                        .find_map(|branch| branch["default"].as_f64())
                })
                .or_else(|| {
                    branches
                        .iter()
                        .find_map(|branch| branch["minimum"].as_f64())
                })
                .unwrap_or(0.0);
            return Ok(Self::NumberChoice {
                presets: choices(presets),
                custom_default,
            });
        }
        if schema["type"] == "boolean" {
            return Ok(Self::Boolean);
        }
        if let Some(values) = schema["enum"].as_array().filter(|v| !v.is_empty()) {
            let mut options = choices(values);
            if let Some(value) = current.filter(|value| !values.contains(value)) {
                options.push(Choice {
                    label: "原值（不符合当前约束）".into(),
                    value: value.clone(),
                });
            }
            return Ok(Self::Choice(options));
        }
        if schema["type"] == "string" && annotation["widget"] == "directory" {
            Ok(Self::Directory)
        } else if schema["type"] == "string" {
            Ok(Self::Text)
        } else {
            Ok(Self::Json {
                multiline: schema["type"] == "object",
            })
        }
    }

    /// 控件索引从 1 开始，0 表示移除覆盖。数值预设的最后一项是自定义输入。
    pub fn value(&self, selected: i32, text: &str) -> Result<Option<Value>, String> {
        if selected == 0 {
            return Ok(None);
        }
        let index = usize::try_from(selected).map_err(|_| "无效选项")? - 1;
        let value = match self {
            Self::Boolean => match index {
                0 => Value::Bool(false),
                1 => Value::Bool(true),
                _ => return Err("无效选项".into()),
            },
            Self::NumberChoice { presets, .. } if index == presets.len() => {
                let number: f64 = text.trim().parse().map_err(|_| "请输入有效数值")?;
                if !number.is_finite() {
                    return Err("请输入有限数值".into());
                }
                serde_json::json!(number)
            }
            Self::Choice(options)
            | Self::NumberChoice {
                presets: options, ..
            } => options.get(index).ok_or("无效选项")?.value.clone(),
            Self::Text | Self::Directory | Self::Json { .. } | Self::Color { .. } => {
                if text.len() > 16 * 1024 {
                    return Err("单个字段超过 16 KiB，请使用配置文件编辑".into());
                }
                if matches!(self, Self::Text | Self::Directory) {
                    Value::String(text.into())
                } else {
                    serde_json::from_str(text).map_err(|e| e.to_string())?
                }
            }
        };
        Ok(Some(value))
    }
}

/// 只解析根 schema 内的引用，并将引用 schema 的同级属性合并到目标上。
///
/// 引用链最多递归 16 层；外部、缺失和循环引用最终均以错误结束，避免表单生成无界递归。
fn resolve(schema: &Value, root: &Value, depth: usize) -> Result<Value, String> {
    if depth > 16 {
        return Err("表单 schema 引用深度超限".into());
    }
    let Some(reference) = schema.get("$ref").and_then(Value::as_str) else {
        return Ok(schema.clone());
    };
    let target = reference
        .strip_prefix('#')
        .and_then(|path| root.pointer(path))
        .ok_or("无效的本地 schema 引用")?;
    let mut result = resolve(target, root, depth + 1)?;
    if let (Some(output), Some(siblings)) = (result.as_object_mut(), schema.as_object()) {
        for (key, value) in siblings {
            if key != "$ref" {
                output.insert(key.clone(), value.clone());
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::Metadata;
    use serde_json::json;

    #[test]
    fn controls_follow_metadata_not_theme_paths() {
        // 任意挂载路径、字段名和预设数量；覆盖引用、单色/双色以及重置索引。
        let metadata = Metadata::from_parts(json!({"ink":"#123456", "scale":"tiny"}), json!({
            "formatVersion":1,
            "schema":{"type":"object", "$defs":{
                "hex":{"type":"string", "pattern":"^#[0-9a-fA-F]{6}$"},
                "paint":{"oneOf":[{"$ref":"#/$defs/hex"},{"type":"object",
                    "properties":{"light":{"$ref":"#/$defs/hex"},"dark":{"$ref":"#/$defs/hex"}},
                    "required":["light","dark"],"additionalProperties":false}]}
            }, "properties":{
                "ink":{"$ref":"#/$defs/paint", "title":"墨色"},
                "scale":{"oneOf":[{"enum":["tiny","huge"]},{"type":"number","minimum":2,"maximum":40}]}
            }},
            "ui":{"fields":{"/ink":{"widget":"color"},"/scale":{"customDefault":12}}}
        })).unwrap();
        let mount = vec!["arbitrary".into()];
        let mut fields = Vec::new();
        collect(
            &metadata.richschema["schema"],
            &metadata,
            &metadata.richschema["ui"],
            &mount,
            &[],
            &metadata.defaults,
            &json!({}),
            &mut fields,
            0,
        )
        .unwrap();
        let color = fields.iter().find(|f| f.key == "ink").unwrap();
        assert_eq!(color.title, "墨色");
        assert!(matches!(
            color.field,
            Field::Color {
                adaptive: true,
                allow_system: false
            }
        ));
        let scale = &fields.iter().find(|f| f.key == "scale").unwrap().field;
        assert!(matches!(
            scale,
            Field::NumberChoice {
                custom_default: 12.0,
                ..
            }
        ));
        assert_eq!(scale.value(1, "").unwrap(), Some(json!("tiny")));
        assert_eq!(scale.value(3, "17").unwrap(), Some(json!(17.0)));
        assert!(scale.value(3, "NaN").is_err());
        assert!(scale.value(4, "17").is_err());
        assert_eq!(scale.value(0, "17").unwrap(), None);
        assert!(resolve(&json!({"$ref":"#"}), &json!({"$ref":"#"}), 0).is_err());
        // 内置描述与后加载的 WASM 描述走同一路径。
        for (defaults, rich, expected_system, expected_count) in [
            (
                include_str!("../../themes/eleven/src/config.json"),
                include_str!("../../themes/eleven/src/config.richschema.json"),
                true,
                3,
            ),
            (
                include_str!("../../themes/wasm/theme-weaselui/config.json"),
                include_str!("../../themes/wasm/theme-weaselui/config.richschema.json"),
                false,
                13,
            ),
        ] {
            let metadata = Metadata::from_parts(
                serde_json::from_str(defaults).unwrap(),
                serde_json::from_str(rich).unwrap(),
            )
            .unwrap();
            let mut fields = Vec::new();
            collect(
                &metadata.richschema["schema"],
                &metadata,
                &metadata.richschema["ui"],
                &mount,
                &[],
                &metadata.defaults,
                &json!({}),
                &mut fields,
                0,
            )
            .unwrap();
            let colors: Vec<_> = fields
                .iter()
                .filter_map(|entry| match entry.field {
                    Field::Color {
                        allow_system,
                        adaptive,
                    } => Some((allow_system, adaptive)),
                    _ => None,
                })
                .collect();
            assert_eq!(colors, vec![(expected_system, true); expected_count]);
        }
    }
}
