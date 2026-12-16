// SPDX-License-Identifier: GPL-3.0-or-later
use super::Snapshot;

fn outcome(code: &str) -> &str {
    match code {
        "success" => "读取成功",
        "timeout" => "等待回复超时",
        "device_asleep" => "设备暂未响应",
        "receiver_absent" => "未连接所选设备",
        "model_confirmation_required" => "待确认接收器型号",
        "unregistered_ecosystem_device" => "检测到未收录设备",
        "protocol_pending_capture" => "检测到待适配设备",
        "interface_or_binding_unavailable" => "接口或绑定不可用",
        "enumeration_error" => "枚举设备失败",
        "invalid_length" => "回复长度异常",
        "invalid_report_id" => "报文编号不符",
        "invalid_command" => "回复命令不符",
        "invalid_checksum" => "报文校验失败",
        "invalid_report" => "回复格式异常",
        "invalid_percent" => "电量超出范围",
        "device_busy" => "设备正忙",
        "open_error" => "打开设备失败",
        "write_error" => "写入请求失败",
        "read_error" => "读取回复失败",
        "io_error" => "设备通信失败",
        "device_changed" => "设备已变更",
        "cancelled" => "查询已取消",
        "" => "等待读取",
        value => value,
    }
}

pub(super) fn query(
    s: &Snapshot,
    state: &str,
    reading: &str,
    priority: bool,
    narrow: bool,
) -> (String, Vec<String>) {
    if s.query_id.is_empty() {
        return (
            format!("● 充电状态 unknown · {state} · {reading}"),
            Vec::new(),
        );
    }
    let mode = match s.query_mode.as_str() {
        "manual" => "手动查询",
        "auto" => "自动查询",
        _ => "查询",
    };
    let elapsed = s
        .elapsed_ms
        .map_or_else(|| "耗时未知".into(), |ms| format!("{ms} ms"));
    let result = outcome(s.status);
    let short = s
        .query_id
        .rsplit_once("-q")
        .map_or_else(|| s.query_id.clone(), |(_, id)| format!("q{id}"));
    let mut summary = format!("{mode} {short} · {elapsed} · {result}");
    let mut detail = vec![format!("{mode}  {}   ·   {elapsed}", s.query_id)];
    if let Some(first) = s.fallback {
        detail.push(format!("有线{}（{first}） · 已回退至无线", outcome(first)));
        summary.push_str(" · 有线转无线");
    }
    detail.push(format!("{result}（{}） · {state}", s.status));
    detail.push(format!("{reading} · 充电状态 unknown · 回复新鲜度未验证"));
    let line = if narrow && priority {
        format!("● {state} · {short} · {elapsed}")
    } else if narrow {
        format!("● {summary} · 查询详情")
    } else if priority {
        format!("● {state} · {summary} · {reading}")
    } else {
        format!("● {summary} · {state} · {reading} · 充电状态 unknown")
    };
    (line, detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn footer_and_detail_preserve_failure_and_retry_identity() {
        let s = Snapshot {
            query_id: "rust-123-q000111-2".into(),
            query_mode: "manual".into(),
            elapsed_ms: Some(426),
            fallback: Some("open_error"),
            status: "invalid_percent",
            ..Default::default()
        };
        let (summary, lines) = query(&s, "上次读数", "固件原报", false, false);
        assert!(summary.starts_with("● 手动查询 q000111-2 · 426 ms · 电量超出范围"));
        assert!(lines[0].contains(&s.query_id));
        assert!(lines[1].contains("打开设备失败（open_error）"));
        assert!(lines[2].contains("invalid_percent"));
        assert!(lines[3].contains("固件原报"));
        let (narrow, details) = query(&s, "上次读数", "固件原报", false, true);
        assert!(narrow.ends_with("查询详情") && narrow.len() < summary.len());
        assert_eq!(details, lines);
    }
    #[test]
    fn important_notices_stay_first_and_demo_does_not_invent_a_query() {
        let mut s = Snapshot::default();
        assert!(query(&s, "模拟数据", "暂无读数", false, false).1.is_empty());
        s.query_id = "q5".into();
        s.status = "timeout";
        s.query_mode = "auto".into();
        let (summary, lines) = query(&s, "保存失败", "疑似休眠", true, false);
        assert!(summary.starts_with("● 保存失败 · 自动查询 q5"));
        assert!(lines.join("\n").contains("疑似休眠"));
    }
}
