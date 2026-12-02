use crate::ops::EditOp;
use serde::{Deserialize, Serialize};

/// ページ単位の編集履歴。
///
/// Zed 流儀の「線形スタック + head」: 履歴は追記のみで、undo は head を戻す。
/// head 以前に新しい操作を適用すると head 以降は破棄される（分岐しない）。
/// 表示は head までの操作を先頭から元画像へ適用してレンダリングする。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EditHistory {
    stack: Vec<EditOp>,
    head: usize,
    /// 内容が変わるたびに増える。レンダリング結果キャッシュの無効化キー。
    revision: u64,
}

impl EditHistory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn apply(&mut self, op: EditOp) {
        self.stack.truncate(self.head);
        self.stack.push(op);
        self.head = self.stack.len();
        self.revision += 1;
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
}