use crate::ops::EditOp;
use serde::{Deserialize, Serialize};

/// 先頭 0 個（空）のプレフィックスハッシュ。実 ops のハッシュと衝突する確率は
/// ハッシュ空間の 2⁻⁶⁴ で無視できる（差分レンダリングの判定のみに使う）。
const EMPTY_PREFIX_HASH: u64 = 0xcbf29ce484222325;

/// 単一 op のハッシュ。差分レンダリングの正当性判定に使う（値の一致のみを
/// 見るためセッション内で決定的であればよく、ハッシュアルゴリズムの安定性は不問）。
/// f32 は `Hash` を実装しないため、決定的なバイト列（JSON）を FNV-1a で畳む。
fn op_hash(op: &EditOp) -> u64 {
    let bytes = serde_json::to_vec(op).unwrap_or_default();
    let mut h: u64 = 0xcbf29ce484222325;
    for b in &bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// プレフィックスハッシュの連接: prev（stack[..n] のハッシュ）へ 1 個の op を足す。
fn combine_prefix(prev: u64, op: &EditOp) -> u64 {
    prev.wrapping_mul(0x100000001b3) ^ op_hash(op).wrapping_add(0x9e3779b9)
}

/// ページ単位の編集履歴。
///
/// Zed 流儀の「線形スタック + head」: 履歴は追記のみで、undo は head を戻す。
/// head 以前に新しい操作を適用すると head 以降は破棄される（分岐しない）。
/// 表示は head までの操作を先頭から元画像へ適用してレンダリングする。
///
/// `prefix_hashes` は stack[..i+1] のハッシュ列で、レンダリング結果の増分
/// キャッシュ（`Book::render_page`）が「キャッシュ時の ops 列が現在の先頭列と
/// 一致するか」を O(1) で判定するために使う。あくまでメモリ内の判定用のため
/// `.miho` には保存しない。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EditHistory {
    stack: Vec<EditOp>,
    head: usize,
    /// 内容が変わるたびに増える。レンダリング結果キャッシュの無効化キー。
    revision: u64,
    /// stack[..i+1] のプレフィックスハッシュ（差分レンダリング用・永続化しない）。
    #[serde(skip)]
    prefix_hashes: Vec<u64>,
}

impl EditHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply(&mut self, op: EditOp) {
        self.stack.truncate(self.head);
        self.rebuild_prefixes();
        let h = match self.prefix_hashes.last() {
            Some(&prev) => combine_prefix(prev, &op),
            None => op_hash(&op),
        };
        self.stack.push(op);
        self.prefix_hashes.push(h);
        self.head = self.stack.len();
        self.revision += 1;
    }

    /// stack 全体のプレフィックスハッシュを再構築する。
    /// 通常は O(1) で何もせず終わる。`.miho` からの復元やスナップショット適用で
    /// prefix_hashes が失われた（または stack と不整合になった）場合にのみ全再計算する。
    pub fn rebuild_prefixes(&mut self) {
        if self.prefix_hashes.len() == self.stack.len() {
            return;
        }
        self.prefix_hashes.clear();
        let mut acc = EMPTY_PREFIX_HASH;
        for op in &self.stack {
            acc = combine_prefix(acc, op);
            self.prefix_hashes.push(acc);
        }
    }

    pub fn undo(&mut self) -> bool {
        if self.head == 0 {
            return false;
        }
        self.head -= 1;
        self.revision += 1;
        true
    }

    pub fn redo(&mut self) -> bool {
        if self.head == self.stack.len() {
            return false;
        }
        self.head += 1;
        self.revision += 1;
        true
    }

    pub fn can_undo(&self) -> bool {
        self.head > 0
    }

    pub fn can_redo(&self) -> bool {
        self.head < self.stack.len()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn len(&self) -> usize {
        self.stack.len()
    }

    pub fn is_empty(&self) -> bool {
        self.stack.is_empty()
    }

    /// 現在適用されている操作列（head まで）。
    pub fn applied(&self) -> &[EditOp] {
        &self.stack[..self.head]
    }

    /// head（適用されている操作数）。
    pub fn head(&self) -> usize {
        self.head
    }

    /// 先頭 len 個の ops のプレフィックスハッシュ。
    /// 復元直後など未計算の場合は None（呼び出し側はフルリプレイへフォールバックする）。
    pub fn prefix_hash(&self, len: usize) -> Option<u64> {
        match len {
            0 => Some(EMPTY_PREFIX_HASH),
            n => self.prefix_hashes.get(n - 1).copied(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rotate(n: i32) -> EditOp {
        EditOp::Rotate { quarter_turns: n }
    }

    #[test]
    fn undo_redo_and_truncation() {
        let mut h = EditHistory::new();
        h.apply(rotate(1));
        h.apply(rotate(2));
        h.apply(rotate(3));
        assert_eq!(h.applied().len(), 3);

        assert!(h.undo());
        assert!(h.undo());
        assert_eq!(h.applied().len(), 1);
        assert_eq!(h.applied()[0], rotate(1));
        assert!(h.can_redo());

        assert!(h.redo());
        assert_eq!(h.applied().len(), 2);

        // head より先に新規適用 → 破棄された操作は redo できなくなる
        h.apply(rotate(9));
        assert_eq!(h.applied().len(), 3);
        assert_eq!(h.applied()[2], rotate(9));
        assert!(!h.can_redo());
        assert!(!h.redo());
    }

    #[test]
    fn revision_increments_on_every_change() {
        let mut h = EditHistory::new();
        assert_eq!(h.revision(), 0);
        h.apply(rotate(1));
        h.apply(rotate(2));
        assert_eq!(h.revision(), 2);
        assert!(h.undo());
        assert!(h.redo());
        // head が 2 なので undo は 2 回成功し、3 回目で失敗する（失敗時は増えない）
        assert!(h.undo());
        assert!(h.undo());
        assert!(!h.undo());
        assert_eq!(h.revision(), 6);
    }

    /// プレフィックスハッシュは undo/redo で不変で、同じ ops 列なら同じ値を返す。
    /// 差分レンダリングはこの性質に依存する（undo 後に redo で戻ったらキャッシュ再利用可）。
    #[test]
    fn prefix_hashes_stable_across_undo_redo() {
        let mut h = EditHistory::new();
        h.apply(rotate(1));
        h.apply(rotate(2));
        // 空・1 個目・2 個目それぞれのプレフィックスハッシュを記録
        let empty = h.prefix_hash(0).unwrap();
        let p1_before = h.prefix_hash(1).unwrap();
        let p2_before = h.prefix_hash(2).unwrap();
        assert_eq!(h.prefix_hash(3), h.prefix_hash(3));
        assert_ne!(empty, p1_before);
        assert_ne!(p1_before, p2_before);

        // undo → redo で同じヘッドに戻ればハッシュも同一（undo 自体はハッシュを変えない）
        assert!(h.undo());
        assert_eq!(h.prefix_hash(2).unwrap(), p2_before);
        assert!(h.redo());
        assert_eq!(h.prefix_hash(2).unwrap(), p2_before);
        assert_eq!(h.prefix_hash(1).unwrap(), p1_before);
    }

    /// head より先へ新規適用すると破棄分のハッシュが変わる（キャッシュ無効化の根拠）。
    #[test]
    fn prefix_hash_changes_when_ops_replaced() {
        let mut h = EditHistory::new();
        h.apply(rotate(1));
        h.apply(rotate(2));
        let p2_ab = h.prefix_hash(2).unwrap();
        h.undo();
        h.apply(rotate(9)); // stack が [1, 9] に置き換わる
        assert_eq!(h.head(), 2);
        assert_ne!(h.prefix_hash(2).unwrap(), p2_ab);
        // 先頭 1 個は変わらない
        let p1 = h.prefix_hash(1).unwrap();
        h.undo();
        h.undo();
        assert_eq!(h.prefix_hash(1), Some(p1));
    }

    /// .miho 復元相当: prefix_hashes が無い状態でも再構築でき、ハッシュが一致する。
    #[test]
    fn rebuild_prefixes_recovers_hashes() {
        let mut h = EditHistory::new();
        h.apply(rotate(1));
        h.apply(rotate(2));
        let p2 = h.prefix_hash(2).unwrap();

        let mut restored = h.clone();
        restored.rebuild_prefixes();
        assert_eq!(restored.prefix_hash(2).unwrap(), p2);

        // 復元後に追記してもチェーンが維持される（apply 内で自動再構築）
        let mut restored2 = h.clone();
        restored2.rebuild_prefixes();
        restored2.apply(rotate(3));
        let mut fresh = h.clone();
        fresh.apply(rotate(3));
        assert_eq!(restored2.prefix_hash(3).unwrap(), fresh.prefix_hash(3).unwrap());
    }
}