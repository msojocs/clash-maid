//! 首页的数据（docs/06-ui.md §4）：最近十分钟的速率曲线，以及当前节点卡片选中的组。
//! 速率每推送一次取一个点（约每秒一次），首页没有打开时也在取，回到首页时曲线是连续的。
//! 内核没有运行时没有推送，曲线停在原处。

use std::collections::VecDeque;
use std::sync::Arc;

use cg_core::proxies::{GroupView, ProxyView};
use cg_mihomo::Traffic;
use chrono::Local;
use gpui_kit::{App, AppContext as _, Context, Entity, SharedString, Subscription};

use crate::models::Live;

/// 曲线上的点数，每秒一个
pub const HISTORY_LEN: usize = 600;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sample {
    /// 取样的时刻，补齐用的空点为空
    pub time: SharedString,
    pub up: u64,
    pub down: u64,
}

/// 最近 [`HISTORY_LEN`] 次取样，旧的在前
#[derive(Debug, Default)]
pub struct History {
    samples: VecDeque<Sample>,
}

impl History {
    pub fn push(&mut self, sample: Sample) {
        if self.samples.len() == HISTORY_LEN {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    /// 前面补上空点凑满 [`HISTORY_LEN`]，曲线从右边长出来
    pub fn padded(&self) -> Vec<Sample> {
        let missing = HISTORY_LEN - self.samples.len();
        std::iter::repeat_n(Sample::default(), missing).chain(self.samples.iter().cloned()).collect()
    }
}

pub struct HomeModel {
    history: History,
    /// 当前节点卡片上选的组
    group: Option<String>,
    _sampler: Subscription,
}

impl HomeModel {
    pub fn new(traffic: &Entity<Live<Traffic>>, cx: &mut App) -> Entity<Self> {
        cx.new(|cx: &mut Context<Self>| Self {
            history: History::default(),
            group: None,
            // 内核每秒推送一次速率，每次推送取一个点
            _sampler: cx.observe(traffic, |this, traffic, cx| {
                let traffic = *traffic.read(cx).get();
                let time = Local::now().format("%H:%M:%S").to_string().into();
                this.history.push(Sample { time, up: traffic.up, down: traffic.down });
                cx.notify();
            }),
        })
    }

    pub fn history(&self) -> &History {
        &self.history
    }

    /// 选过的组还能看到就用它，否则用第一个可见的组
    pub fn group<'a>(&self, view: &'a ProxyView) -> Option<&'a Arc<GroupView>> {
        pick_group(view, self.group.as_deref())
    }

    pub fn set_group(&mut self, group: String, cx: &mut Context<Self>) {
        self.group = Some(group);
        cx.notify();
    }
}

fn pick_group<'a>(view: &'a ProxyView, chosen: Option<&str>) -> Option<&'a Arc<GroupView>> {
    chosen.and_then(|name| view.visible_groups().find(|g| g.name() == name)).or_else(|| view.visible_groups().next())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(n: u64) -> Sample {
        Sample { time: n.to_string().into(), up: n, down: n * 2 }
    }

    #[test]
    fn keeps_the_latest_samples() {
        let mut history = History::default();
        let padded = history.padded();
        assert_eq!(padded.len(), HISTORY_LEN);
        assert!(padded.iter().all(|s| *s == Sample::default()));

        history.push(sample(1));
        history.push(sample(2));
        let padded = history.padded();
        assert_eq!(padded.len(), HISTORY_LEN);
        assert_eq!(padded[HISTORY_LEN - 2..], [sample(1), sample(2)]);
        assert_eq!(padded[HISTORY_LEN - 3], Sample::default());

        for n in 3..=HISTORY_LEN as u64 + 5 {
            history.push(sample(n));
        }
        let padded = history.padded();
        assert_eq!(padded.len(), HISTORY_LEN);
        assert_eq!(padded[0], sample(6));
        assert_eq!(padded[HISTORY_LEN - 1], sample(HISTORY_LEN as u64 + 5));
    }

    #[test]
    fn picks_a_visible_group() {
        use cg_mihomo::{Proxy, TunnelMode};
        use serde_json::json;

        let proxies = [
            json!({"name": "A", "type": "Vmess"}),
            json!({"name": "Main", "type": "Selector", "now": "A", "all": ["A"]}),
            json!({"name": "Other", "type": "Selector", "now": "A", "all": ["A"]}),
            json!({"name": "Secret", "type": "Selector", "now": "A", "all": ["A"], "hidden": true}),
            json!({"name": "GLOBAL", "type": "Selector", "now": "A", "all": ["Main", "Other", "Secret"]}),
        ]
        .into_iter()
        .map(|v| {
            let p: Proxy = serde_json::from_value(v).unwrap();
            (p.name.clone(), p)
        })
        .collect::<std::collections::HashMap<_, _>>();
        let name = |g: Option<&Arc<GroupView>>| g.map(|g| g.name().to_owned());

        let view = ProxyView::build(TunnelMode::Rule, proxies.clone(), Default::default());
        assert_eq!(name(pick_group(&view, None)).as_deref(), Some("Main"));
        assert_eq!(name(pick_group(&view, Some("Other"))).as_deref(), Some("Other"));
        // 隐藏的组和不存在的组都退回第一个
        assert_eq!(name(pick_group(&view, Some("Secret"))).as_deref(), Some("Main"));
        assert_eq!(name(pick_group(&view, Some("Gone"))).as_deref(), Some("Main"));

        let view = ProxyView::build(TunnelMode::Global, proxies.clone(), Default::default());
        assert_eq!(name(pick_group(&view, Some("Main"))).as_deref(), Some("GLOBAL"));
        let view = ProxyView::build(TunnelMode::Direct, proxies, Default::default());
        assert!(pick_group(&view, Some("Main")).is_none());
    }
}
