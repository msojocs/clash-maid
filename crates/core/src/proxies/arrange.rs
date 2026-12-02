//! 代理页组内的筛选与排序（docs/06-ui.md §4）。只决定展示顺序，不改变组本身。

use std::cmp::Ordering;
use std::iter::Peekable;
use std::str::Chars;

use super::delay::{DelayMap, DelayState};
use super::view::{GroupView, Member};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SortMode {
    /// 配置文件中的顺序
    #[default]
    Default,
    /// 延迟从低到高，超时和失败其次，没有结果的最后
    Delay,
    /// 名字的自然顺序：`HK 2` 在 `HK 10` 之前
    Name,
}

impl SortMode {
    pub fn next(self) -> Self {
        match self {
            Self::Default => Self::Delay,
            Self::Delay => Self::Name,
            Self::Name => Self::Default,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Delay => "delay",
            Self::Name => "name",
        }
    }
}

/// 组内要展示的成员在 `group.members` 中的序号。
/// `filter` 按空白分成若干词，每个词都要出现在名字或类型中（不区分大小写）。
pub fn arrange(group: &GroupView, mode: SortMode, filter: &str, delays: &DelayMap, url: &str) -> Vec<usize> {
    let terms: Vec<String> = filter.split_whitespace().map(str::to_lowercase).collect();
    let mut picked: Vec<usize> = group
        .members
        .iter()
        .enumerate()
        .filter(|(_, m)| terms.is_empty() || matches(m, &terms))
        .map(|(i, _)| i)
        .collect();
    let members = &group.members;
    match mode {
        SortMode::Default => {}
        SortMode::Delay => picked.sort_by_cached_key(|&i| delay_key(&members[i], delays, url)),
        SortMode::Name => picked.sort_by(|&a, &b| natural_cmp(members[a].name(), members[b].name())),
    }
    picked
}

fn matches(member: &Member, terms: &[String]) -> bool {
    let name = member.name().to_lowercase();
    let kind = member.proxy().map(|p| p.kind.as_str().to_lowercase()).unwrap_or_default();
    terms.iter().all(|t| name.contains(t.as_str()) || kind.contains(t.as_str()))
}

fn delay_key(member: &Member, delays: &DelayMap, url: &str) -> (u8, u32) {
    match member.proxy().and_then(|p| delays.get(p, url)) {
        Some(DelayState::Ms(ms)) => (0, ms),
        Some(DelayState::Timeout | DelayState::Failed(_)) => (1, 0),
        Some(DelayState::Testing) | None => (2, 0),
    }
}

/// 数字串按数值比较，其余字符不区分大小写；完全相同时保持原顺序（稳定排序）
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        let ord = match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let (x, y) = (digits(&mut a), digits(&mut b));
                let (x, y) = (x.trim_start_matches('0'), y.trim_start_matches('0'));
                x.len().cmp(&y.len()).then_with(|| x.cmp(y))
            }
            (Some(x), Some(y)) => {
                a.next();
                b.next();
                x.to_lowercase().cmp(y.to_lowercase())
            }
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
}

fn digits(chars: &mut Peekable<Chars<'_>>) -> String {
    let mut s = String::new();
    while let Some(c) = chars.next_if(char::is_ascii_digit) {
        s.push(c);
    }
    s
}
