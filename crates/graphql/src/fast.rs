//! Hash maps and sets for keys hashed on every row: column names and
//! relationship keys. foldhash is several times faster than the standard
//! SipHash on short keys, and its per-process random seed still keeps the
//! hash values of keys from the database or the client unpredictable.

pub type HashMap<K, V> = std::collections::HashMap<K, V, foldhash::fast::RandomState>;
pub type HashSet<K> = std::collections::HashSet<K, foldhash::fast::RandomState>;
