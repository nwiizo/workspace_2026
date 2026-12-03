//! 走行中に何度も引く表の型（foldhash の速いハッシュ。外から来るキーの衝突攻撃を考えなくてよい内部の表だけに使う）
use std::collections::{HashMap, HashSet};

pub(crate) type FastMap<K, V> = HashMap<K, V, foldhash::fast::RandomState>;
pub(crate) type FastSet<T> = HashSet<T, foldhash::fast::RandomState>;
