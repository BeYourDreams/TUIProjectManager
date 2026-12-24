// 回归测试：忠实复制 app.rs::opencode_settings_ui 的「删除供应商 / 删除模型」流程。
// 背景：原实现在 for i in 0..n 循环里直接 providers.remove(i) / models.remove(mi)，
// 删掉靠前的一个后，循环继续用旧下标访问 → 下标越界 panic → 整个软件闪退
// （用户报：设置 → opencode 供应商 → 删除供应商 → 程序崩溃）。
// 现改为：循环内只记录待删下标，循环结束后统一删除（与 pi 侧 provider_list_ui 一致）。
// 注：集成测试无法链接 bin crate，故此处按 app.rs 逻辑复制一份最小实现。
// cargo test --test oc_provider_delete

#[derive(Debug, Clone, PartialEq)]
struct Model {
    id: String,
}

#[derive(Debug, Clone, PartialEq)]
struct Prov {
    id: String,
    models: Vec<Model>,
}

/// 复制 app.rs::opencode_settings_ui 的删除流程。
/// target_provider: 本帧点了「删除供应商」的行下标；None = 没点。
/// target_model: 本帧点了「删除模型」的行下标；None = 没点。
fn render_frame(
    providers: &mut Vec<Prov>,
    target_provider: Option<usize>,
    target_model: Option<(usize, usize)>,
) {
    let n = providers.len();
    let mut provider_remove: Option<usize> = None;
    for i in 0..n {
        let mut model_remove: Option<usize> = None;
        let n_models = providers[i].models.len();
        for mi in 0..n_models {
            // 同一帧里对 models[mi] 的访问（原崩溃点之一）。
            let _ = &providers[i].models[mi].id;
            if target_model == Some((i, mi)) {
                model_remove = Some(mi);
            }
        }
        if let Some(mi) = model_remove {
            providers[i].models.remove(mi);
        }
        // 同一帧里对 providers[i] 的访问（原崩溃点）。
        let _ = &providers[i].id;
        if target_provider == Some(i) {
            provider_remove = Some(i);
        }
    }
    if let Some(i) = provider_remove {
        providers.remove(i);
    }
}

fn provs(ids: &[(&str, &[&str])]) -> Vec<Prov> {
    ids.iter()
        .map(|(id, ms)| Prov {
            id: id.to_string(),
            models: ms.iter().map(|m| Model { id: m.to_string() }).collect(),
        })
        .collect()
}

#[test]
fn delete_first_provider_keeps_others() {
    let mut v = provs(&[("1", &["1"]), ("2", &["2"]), ("3", &["3"])]);
    render_frame(&mut v, Some(0), None);
    let ids: Vec<&str> = v.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, vec!["2", "3"]);
}

#[test]
fn delete_middle_provider_keeps_others() {
    let mut v = provs(&[("1", &["1"]), ("2", &["2"]), ("3", &["3"])]);
    render_frame(&mut v, Some(1), None);
    let ids: Vec<&str> = v.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, vec!["1", "3"]);
}

#[test]
fn delete_middle_model_keeps_others() {
    let mut v = provs(&[("1", &["a", "b", "c"])]);
    render_frame(&mut v, None, Some((0, 1)));
    let ms: Vec<&str> = v[0].models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ms, vec!["a", "c"]);
}

#[test]
fn delete_last_provider_empties_list() {
    let mut v = provs(&[("1", &["1"])]);
    render_frame(&mut v, Some(0), None);
    assert!(v.is_empty());
}
