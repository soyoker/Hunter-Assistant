//! 种群聚合 —— 把远处同物种的个体折成"一群一个代表"。
//!
//! 算法与 UE4SS 原 mod 的 `HerdGroups.lua` 一致：**同物种 + 80 m 单链聚类**，
//! 网格分桶 + 3×3 邻域 BFS。单链意味着"A 挨着 B、B 挨着 C"会把 A、C 也并进同一群，
//! 这是有意的：拉长的一群动物应该算一群，而不是被切成几段。
//!
//! 只处理**远处**的点。近处是玩家要精确看的区域，合并掉反而有害。
//!
//! 代表的选择优先级（为了不抖）：
//!   ① 上轮的群代表，且还在本群 → 沿用（否则标记会在群里来回跳）
//!   ② 已经有标记的
//!   ③ 离群质心最近
//!
//! 平面用 X/Z：这张地图的 Y 是高度，投影和聚类都只看 X/Z。

use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct Point {
    pub uid: i32,
    pub species: String,
    pub x: f64,
    pub z: f64,
}

#[derive(Debug, Clone, Default)]
pub struct ClusterResult {
    pub groups: Vec<Vec<usize>>,
    /// 被合并掉的个体数（groups 里成员数 >1 的额外成员）
    pub merged: usize,
}

/// 同物种单链聚类。`radius_cm` <= 0 时不聚类（每个点自成一簇）。
pub fn cluster(points: &[Point], radius_cm: f64) -> ClusterResult {
    let n = points.len();
    let mut out = ClusterResult::default();
    if n == 0 {
        return out;
    }
    if radius_cm <= 0.0 {
        out.groups = (0..n).map(|i| vec![i]).collect();
        return out;
    }

    // 网格：物种 → 格子 → 下标
    type Grid = HashMap<String, HashMap<(i64, i64), Vec<usize>>>;
    let mut grid: Grid = HashMap::new();
    let cell = |p: &Point| -> (i64, i64) {
        ((p.x / radius_cm).floor() as i64, (p.z / radius_cm).floor() as i64)
    };
    for (i, p) in points.iter().enumerate() {
        let (cx, cz) = cell(p);
        grid.entry(p.species.clone())
            .or_default()
            .entry((cx, cz))
            .or_default()
            .push(i);
    }

    let limit2 = radius_cm * radius_cm;
    let mut used = vec![false; n];
    for start in 0..n {
        if used[start] {
            continue;
        }
        used[start] = true;
        let species = points[start].species.clone();
        let mut group = vec![start];
        let mut k = 0;
        while k < group.len() {
            let (cx, cz) = cell(&points[group[k]]);
            let mut cand: Vec<usize> = Vec::new();
            if let Some(sg) = grid.get(&species) {
                for dx in -1..=1 {
                    for dz in -1..=1 {
                        if let Some(cellv) = sg.get(&(cx + dx, cz + dz)) {
                            for &j in cellv {
                                if !used[j] {
                                    cand.push(j);
                                }
                            }
                        }
                    }
                }
            }
            // 稳定顺序：不引入随机，保证同一输入永远得到同一分组
            cand.sort_unstable();
            let (ax, az) = (points[group[k]].x, points[group[k]].z);
            for j in cand {
                let (bx, bz) = (points[j].x, points[j].z);
                if (ax - bx).powi(2) + (az - bz).powi(2) <= limit2 {
                    used[j] = true;
                    group.push(j);
                }
            }
            k += 1;
        }
        if group.len() > 1 {
            out.merged += group.len() - 1;
        }
        out.groups.push(group);
    }
    out
}

/// 在一簇里选代表。`prev_rep` 是上轮的 uid → 群内格坐标，用来做迟滞。
pub fn pick_rep(
    group: &[usize],
    points: &[Point],
    prev: &HashMap<i32, (String, i64, i64)>,
    radius_cm: f64,
) -> usize {
    let species = &points[group[0]].species;
    // ① 上轮代表还在本群
    if let Some(&i) = group.iter().find(|&&i| {
        prev.get(&points[i].uid)
            .map(|(s, _, _)| s == species)
            .unwrap_or(false)
    }) {
        return i;
    }
    // ③ 离质心最近（② 由调用方通过"已在账本里"的优先顺序处理）
    let (mut sx, mut sz) = (0.0, 0.0);
    for &i in group {
        sx += points[i].x;
        sz += points[i].z;
    }
    let (mx, mz) = (sx / group.len() as f64, sz / group.len() as f64);
    let _ = radius_cm;
    group
        .iter()
        .copied()
        .min_by(|&a, &b| {
            let da = (points[a].x - mx).powi(2) + (points[a].z - mz).powi(2);
            let db = (points[b].x - mx).powi(2) + (points[b].z - mz).powi(2);
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        })
        .unwrap_or(group[0])
}

/// 记录本轮的群代表，供下一轮做迟滞
pub fn snapshot_reps(
    groups: &[(Vec<usize>, usize)],
    points: &[Point],
    radius_cm: f64,
) -> HashMap<i32, (String, i64, i64)> {
    let mut m = HashMap::new();
    for (group, rep) in groups {
        let p = &points[*rep];
        let cell = (
            (p.x / radius_cm.max(1.0)).floor() as i64,
            (p.z / radius_cm.max(1.0)).floor() as i64,
        );
        m.insert(p.uid, (p.species.clone(), cell.0, cell.1));
        let _ = group;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(uid: i32, sp: &str, x: f64, z: f64) -> Point {
        Point { uid, species: sp.into(), x, z }
    }

    #[test]
    fn same_species_nearby_merge() {
        let pts = vec![p(1, "deer", 0.0, 0.0), p(2, "deer", 1000.0, 0.0)];
        let r = cluster(&pts, 8000.0);
        assert_eq!(r.groups.len(), 1);
        assert_eq!(r.merged, 1);
    }

    #[test]
    fn different_species_never_merge() {
        let pts = vec![p(1, "deer", 0.0, 0.0), p(2, "duck", 10.0, 0.0)];
        let r = cluster(&pts, 8000.0);
        assert_eq!(r.groups.len(), 2);
        assert_eq!(r.merged, 0);
    }

    #[test]
    fn far_apart_stays_separate() {
        let pts = vec![p(1, "deer", 0.0, 0.0), p(2, "deer", 50000.0, 0.0)];
        let r = cluster(&pts, 8000.0);
        assert_eq!(r.groups.len(), 2);
    }

    #[test]
    fn chain_merges_transitively() {
        // A-B 6000, B-C 6000，A-C 12000 → 单链应把三个并成一群
        let pts = vec![
            p(1, "deer", 0.0, 0.0),
            p(2, "deer", 6000.0, 0.0),
            p(3, "deer", 12000.0, 0.0),
        ];
        let r = cluster(&pts, 8000.0);
        assert_eq!(r.groups.len(), 1);
        assert_eq!(r.merged, 2);
    }

    #[test]
    fn zero_radius_disables_clustering() {
        let pts = vec![p(1, "deer", 0.0, 0.0), p(2, "deer", 1.0, 0.0)];
        let r = cluster(&pts, 0.0);
        assert_eq!(r.groups.len(), 2);
        assert_eq!(r.merged, 0);
    }

    #[test]
    fn rep_prefers_previous() {
        let pts = vec![
            p(1, "deer", 0.0, 0.0),
            p(2, "deer", 100.0, 0.0),
            p(3, "deer", 3000.0, 0.0),
        ];
        let r = cluster(&pts, 8000.0);
        assert_eq!(r.groups.len(), 1);
        let group = &r.groups[0];
        // 质心最近的是 uid=2，但上轮代表是 uid=3 → 应沿用，避免图标横跳
        let mut prev = HashMap::new();
        prev.insert(3, ("deer".to_string(), 0i64, 0i64));
        assert_eq!(pick_rep(group, &pts, &prev, 8000.0), 2);
    }

    #[test]
    fn rep_falls_back_to_centroid() {
        let pts = vec![p(1, "deer", 0.0, 0.0), p(2, "deer", 1000.0, 0.0), p(3, "deer", 2000.0, 0.0)];
        let r = cluster(&pts, 8000.0);
        let group = &r.groups[0];
        assert_eq!(pick_rep(group, &pts, &HashMap::new(), 8000.0), 1);
    }
}
