//! `nf_tables` over netlink: the objects and expressions Orbit's table uses, the one atomic batch that replaces the table,
//! and the dumps the executor reads back.
//!
//! It follows the kernel UAPI headers `linux/netfilter/nf_tables.h` (`NFT_MSG_*`, `NFTA_*`, `NFT_META_*`, `NFT_CT_*`,
//! `NFT_PAYLOAD_*`, `NFT_REG*`, `NFT_SET_*`, `NFT_CMP_*`), `linux/netfilter/nfnetlink.h` (`NFNL_SUBSYS_NFTABLES`,
//! `NFNL_MSG_BATCH_*`), `linux/netfilter.h` (`NF_DROP`, `NF_ACCEPT`, `NF_INET_*`, `NFPROTO_*`) and
//! `linux/netfilter/nf_conntrack_common.h` (`IP_CT_*` state bits, `IPS_DST_NAT`). The comment encoding is libnftnl's
//! user-data TLV layout (type, length, value), so `nft list` shows Orbit's comments; no library code is copied.
//!
//! Only the encoding is here, so it is testable anywhere; [`crate::kernel`] sends it.

use crate::nl::{self, Writer};

/// `NFPROTO_INET`.
pub const FAMILY_INET: u8 = 1;
/// `NFPROTO_IPV4`.
pub const NFPROTO_IPV4: u8 = 2;
/// `NFPROTO_IPV6`.
pub const NFPROTO_IPV6: u8 = 10;

const SUBSYS: u16 = 10 << 8;
const BATCH_BEGIN: u16 = 0x10;
const BATCH_END: u16 = 0x11;
/// `NFT_MSG_NEWTABLE`.
pub const MSG_NEWTABLE: u16 = 0;
/// `NFT_MSG_GETTABLE`.
pub const MSG_GETTABLE: u16 = 1;
/// `NFT_MSG_DELTABLE`.
pub const MSG_DELTABLE: u16 = 2;
/// `NFT_MSG_NEWCHAIN`.
pub const MSG_NEWCHAIN: u16 = 3;
/// `NFT_MSG_GETCHAIN`.
pub const MSG_GETCHAIN: u16 = 4;
/// `NFT_MSG_NEWRULE`.
pub const MSG_NEWRULE: u16 = 6;
/// `NFT_MSG_GETRULE`.
pub const MSG_GETRULE: u16 = 7;
/// `NFT_MSG_NEWSET`.
pub const MSG_NEWSET: u16 = 9;
/// `NFT_MSG_GETSETELEM`.
pub const MSG_GETSETELEM: u16 = 13;

// NFTA_TABLE_*, NFTA_CHAIN_*, NFTA_HOOK_*, NFTA_RULE_*, NFTA_SET_*, NFTA_SET_DESC_*, NFTA_SET_ELEM_*, NFTA_LIST_ELEM,
// NFTA_EXPR_*, NFTA_DATA_*, NFTA_VERDICT_*.
const TABLE_NAME: u16 = 1;
const TABLE_USERDATA: u16 = 6;
const CHAIN_TABLE: u16 = 1;
const CHAIN_NAME: u16 = 3;
const CHAIN_HOOK: u16 = 4;
const CHAIN_POLICY: u16 = 5;
const CHAIN_TYPE: u16 = 7;
const HOOK_HOOKNUM: u16 = 1;
const HOOK_PRIORITY: u16 = 2;
const RULE_TABLE: u16 = 1;
const RULE_CHAIN: u16 = 2;
const RULE_HANDLE: u16 = 3;
const RULE_EXPRESSIONS: u16 = 4;
const RULE_USERDATA: u16 = 7;
const SET_TABLE: u16 = 1;
const SET_NAME: u16 = 2;
const SET_FLAGS: u16 = 3;
const SET_KEY_TYPE: u16 = 4;
const SET_KEY_LEN: u16 = 5;
const SET_DESC: u16 = 9;
const SET_ID: u16 = 10;
const SET_TIMEOUT: u16 = 11;
const SET_DESC_SIZE: u16 = 1;
const SET_DESC_CONCAT: u16 = 2;
const SET_FIELD_LEN: u16 = 1;
const ELEM_LIST_TABLE: u16 = 1;
const ELEM_LIST_SET: u16 = 2;
const ELEM_LIST_ELEMENTS: u16 = 3;
const ELEM_KEY: u16 = 1;
const LIST_ELEM: u16 = 1;
const EXPR_NAME: u16 = 1;
const EXPR_DATA: u16 = 2;
const DATA_VALUE: u16 = 1;
const DATA_VERDICT: u16 = 2;
const VERDICT_CODE: u16 = 1;
const VERDICT_CHAIN: u16 = 2;
/// `NFT_SET_TIMEOUT | NFT_SET_EVAL | NFT_SET_CONCAT`: a dynamic set whose elements age out, keyed by a concatenation.
const SET_DYNAMIC: u32 = 0x10 | 0x20 | 0x80;

/// `NFT_REG_VERDICT`.
pub const REG_VERDICT: u32 = 0;
/// `NFT_REG32_00`: the first 32-bit register; `NFT_REG32_00 + n` is the n-th.
pub const REG32: u32 = 8;

macro_rules! codes {
    ($(#[$doc:meta])* $name:ident { $($(#[$cdoc:meta])* $const:ident = $value:expr;)* }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $name(u32);

        impl $name {
            $($(#[$cdoc])* pub const $const: Self = Self($value);)*

            /// The wire value.
            #[must_use]
            pub const fn value(self) -> u32 {
                self.0
            }
        }
    };
}

codes! {
    /// `NFT_META_*` keys this crate loads.
    MetaKey {
        /// `NFT_META_IIFNAME` (16 bytes).
        IIFNAME = 6;
        /// `NFT_META_OIFNAME` (16 bytes).
        OIFNAME = 7;
        /// `NFT_META_NFPROTO` (1 byte).
        NFPROTO = 15;
        /// `NFT_META_L4PROTO` (1 byte).
        L4PROTO = 16;
    }
}

codes! {
    /// `NFT_CT_*` keys this crate loads.
    CtKey {
        /// `NFT_CT_STATE` (host-order u32 bitmask).
        STATE = 0;
        /// `NFT_CT_STATUS` (host-order u32 bitmask).
        STATUS = 2;
        /// `NFT_CT_PROTOCOL` (1 byte; needs a direction).
        PROTOCOL = 10;
        /// `NFT_CT_PROTO_DST` (2 bytes, network order; needs a direction).
        PROTO_DST = 12;
        /// `NFT_CT_SRC_IP` (4 bytes; needs a direction).
        SRC_IP = 19;
        /// `NFT_CT_SRC_IP6` (16 bytes; needs a direction).
        SRC_IP6 = 21;
    }
}

codes! {
    /// `NFT_PAYLOAD_*_HEADER` bases.
    Base {
        /// `NFT_PAYLOAD_NETWORK_HEADER`.
        NETWORK = 1;
        /// `NFT_PAYLOAD_TRANSPORT_HEADER`.
        TRANSPORT = 2;
    }
}

codes! {
    /// `NFT_CMP_*`.
    CmpOp {
        /// `NFT_CMP_EQ`.
        EQ = 0;
        /// `NFT_CMP_NEQ`.
        NEQ = 1;
        /// `NFT_CMP_LTE`.
        LTE = 3;
        /// `NFT_CMP_GTE`.
        GTE = 5;
    }
}

/// A rule's verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Verdict {
    /// `NF_ACCEPT`.
    Accept,
    /// `NF_DROP`.
    Drop,
    /// `NFT_GOTO` to a regular chain.
    Goto(String),
}

/// One expression of a rule, as Orbit's rules use them.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Expr {
    /// `meta`: load a key into `dreg`.
    Meta {
        /// The key.
        key: MetaKey,
        /// The destination register.
        dreg: u32,
    },
    /// `cmp`: compare `sreg` with `data`; a mismatch ends the rule.
    Cmp {
        /// The source register.
        sreg: u32,
        /// The comparison.
        op: CmpOp,
        /// The value, in the byte order of the loaded data.
        data: Vec<u8>,
    },
    /// `payload`: load `len` bytes at `offset` of a header into `dreg`.
    Payload {
        /// The destination register.
        dreg: u32,
        /// The header.
        base: Base,
        /// The offset in the header.
        offset: u32,
        /// The length.
        len: u32,
    },
    /// `bitwise`: `dreg = (sreg & mask) ^ xor`.
    Bitwise {
        /// The source and destination register.
        reg: u32,
        /// The mask; its length is the operand length.
        mask: Vec<u8>,
        /// The xor value, as long as the mask.
        xor: Vec<u8>,
    },
    /// `ct`: load a conntrack key into `dreg`; `direction` 0 is the original tuple.
    Ct {
        /// The destination register.
        dreg: u32,
        /// The key.
        key: CtKey,
        /// The tuple direction for tuple keys.
        direction: Option<u8>,
    },
    /// `counter`: packets and bytes.
    Counter,
    /// `immediate`: load a value into a data register.
    Immediate {
        /// The destination register.
        dreg: u32,
        /// The value.
        data: Vec<u8>,
    },
    /// `immediate` into the verdict register.
    Verdict(Verdict),
    /// `dynset`: add the key in `sreg_key` to a dynamic set.
    Dynset {
        /// The set's name.
        set: String,
        /// The set's id in the same batch.
        set_id: u32,
        /// The register that holds the key.
        sreg_key: u32,
    },
    /// `limit`: packets per unit, with a burst; over the limit the rule ends.
    Limit {
        /// Packets per unit.
        rate: u64,
        /// The unit in seconds.
        unit_seconds: u64,
        /// The burst in packets.
        burst: u32,
    },
    /// `log` with a prefix, to the kernel log.
    Log {
        /// The prefix.
        prefix: String,
    },
    /// An expression this crate does not write, read back by its name.
    Other(String),
}

codes! {
    /// A base chain's hook.
    Hook {
        /// `NF_INET_LOCAL_IN`.
        INPUT = 1;
        /// `NF_INET_FORWARD`.
        FORWARD = 2;
    }
}

/// One chain: a base chain with its hook, priority and policy, or a regular chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chain {
    /// The name.
    pub name: String,
    /// The hook, priority and whether the policy drops; `None` for a regular chain.
    pub base: Option<(Hook, i32, bool)>,
}

/// One dynamic set keyed by a concatenation of fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Set {
    /// The name.
    pub name: String,
    /// The id that rules in the same batch refer to.
    pub id: u32,
    /// The concatenated key's type, `nft`'s `TYPE_*` ids joined 6 bits each, for `nft list` only.
    pub key_type: u32,
    /// Each field's length in bytes, before the 4-byte padding.
    pub fields: Vec<u32>,
    /// The most elements it holds.
    pub size: u32,
    /// How long an element lives.
    pub timeout_ms: u64,
}

impl Set {
    /// The key's length: each field padded to 4 bytes.
    #[must_use]
    pub fn key_len(&self) -> u32 {
        self.fields.iter().map(|len| len.div_ceil(4) * 4).sum()
    }
}

/// One rule: its chain, its comment and its expressions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// The chain.
    pub chain: String,
    /// The comment, shown by `nft list` and read back by the executor.
    pub comment: String,
    /// The expressions, in order.
    pub exprs: Vec<Expr>,
}

/// A whole table: its name, its comment (which carries the policy's identity), chains, sets and rules in order.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Ruleset {
    /// The table's name in the `inet` family.
    pub table: String,
    /// The table comment.
    pub comment: String,
    /// Chains, in creation order.
    pub chains: Vec<Chain>,
    /// Sets.
    pub sets: Vec<Set>,
    /// Rules, in order within each chain.
    pub rules: Vec<Rule>,
}

/// libnftnl's user-data TLV with one comment (type 0), as `nft` writes and reads it.
///
/// # Panics
///
/// When the comment is 255 bytes or longer; the policy refuses those first.
#[must_use]
pub fn comment_tlv(text: &str) -> Vec<u8> {
    let len = u8::try_from(text.len() + 1).expect("a comment is shorter than 255 bytes");
    let mut out = vec![0, len];
    out.extend_from_slice(text.as_bytes());
    out.push(0);
    out
}

/// The comment of a user-data TLV, when it has one.
#[must_use]
pub fn comment_of(mut udata: &[u8]) -> Option<String> {
    while let [kind, len, rest @ ..] = udata {
        let len = usize::from(*len);
        let value = rest.get(..len)?;
        let next = &rest[len..];
        if *kind == 0 {
            return nl::string(value);
        }
        udata = next;
    }
    None
}

fn nfgen(family: u8, res_id: u16) -> [u8; 4] {
    let id = res_id.to_be_bytes();
    [family, 0, id[0], id[1]]
}

fn data(w: &mut Writer, kind: u16, value: &[u8]) {
    w.open(kind);
    w.bytes(DATA_VALUE, value);
    w.close();
}

fn expr(w: &mut Writer, e: &Expr) {
    w.open(LIST_ELEM);
    let name = match e {
        Expr::Meta { .. } => "meta",
        Expr::Cmp { .. } => "cmp",
        Expr::Payload { .. } => "payload",
        Expr::Bitwise { .. } => "bitwise",
        Expr::Ct { .. } => "ct",
        Expr::Counter => "counter",
        Expr::Immediate { .. } | Expr::Verdict(_) => "immediate",
        Expr::Dynset { .. } => "dynset",
        Expr::Limit { .. } => "limit",
        Expr::Log { .. } => "log",
        Expr::Other(name) => name.as_str(),
    };
    w.string(EXPR_NAME, name);
    w.open(EXPR_DATA);
    match e {
        // NFTA_META_DREG 1, NFTA_META_KEY 2.
        Expr::Meta { key, dreg } => {
            w.be32(1, *dreg);
            w.be32(2, key.value());
        }
        // NFTA_CMP_SREG 1, NFTA_CMP_OP 2, NFTA_CMP_DATA 3.
        Expr::Cmp { sreg, op, data: value } => {
            w.be32(1, *sreg);
            w.be32(2, op.value());
            data(w, 3, value);
        }
        // NFTA_PAYLOAD_DREG 1, BASE 2, OFFSET 3, LEN 4.
        Expr::Payload { dreg, base, offset, len } => {
            w.be32(1, *dreg);
            w.be32(2, base.value());
            w.be32(3, *offset);
            w.be32(4, *len);
        }
        // NFTA_BITWISE_SREG 1, DREG 2, LEN 3, MASK 4, XOR 5.
        Expr::Bitwise { reg, mask, xor } => {
            w.be32(1, *reg);
            w.be32(2, *reg);
            w.be32(3, u32::try_from(mask.len()).expect("a mask is short"));
            data(w, 4, mask);
            data(w, 5, xor);
        }
        // NFTA_CT_DREG 1, KEY 2, DIRECTION 3 (u8).
        Expr::Ct { dreg, key, direction } => {
            w.be32(1, *dreg);
            w.be32(2, key.value());
            if let Some(direction) = direction {
                w.bytes(3, &[*direction]);
            }
        }
        // NFTA_COUNTER_BYTES 1, PACKETS 2.
        Expr::Counter => {
            w.be64(1, 0);
            w.be64(2, 0);
        }
        // NFTA_IMMEDIATE_DREG 1, DATA 2.
        Expr::Immediate { dreg, data: value } => {
            w.be32(1, *dreg);
            data(w, 2, value);
        }
        Expr::Verdict(verdict) => {
            w.be32(1, REG_VERDICT);
            w.open(2);
            w.open(DATA_VERDICT);
            match verdict {
                Verdict::Accept => w.be32(VERDICT_CODE, 1),
                Verdict::Drop => w.be32(VERDICT_CODE, 0),
                Verdict::Goto(chain) => {
                    // NFT_GOTO is -4.
                    w.be32(VERDICT_CODE, u32::from_ne_bytes((-4i32).to_ne_bytes()));
                    w.string(VERDICT_CHAIN, chain);
                }
            }
            w.close();
            w.close();
        }
        // NFTA_DYNSET_SET_NAME 1, SET_ID 2, OP 3 (NFT_DYNSET_OP_ADD 0), SREG_KEY 4.
        Expr::Dynset { set, set_id, sreg_key } => {
            w.string(1, set);
            w.be32(2, *set_id);
            w.be32(3, 0);
            w.be32(4, *sreg_key);
        }
        // NFTA_LIMIT_RATE 1, UNIT 2, BURST 3, TYPE 4 (NFT_LIMIT_PKTS 0).
        Expr::Limit { rate, unit_seconds, burst } => {
            w.be64(1, *rate);
            w.be64(2, *unit_seconds);
            w.be32(3, *burst);
            w.be32(4, 0);
        }
        // NFTA_LOG_PREFIX 2.
        Expr::Log { prefix } => w.string(2, prefix),
        Expr::Other(_) => {}
    }
    w.close();
    w.close();
}

/// The one transaction that replaces the table: begin, add the table (a no-op when it exists), delete it, add it again
/// with its comment, its sets, chains and rules, end. The kernel applies all of it or none of it, and no packet sees a
/// half-built table. With `ruleset: None` the batch only deletes `table` (add first, so a missing table is no error).
#[must_use]
pub fn replace_batch(table: &str, ruleset: Option<&Ruleset>, first_seq: u32) -> (Vec<u8>, u32) {
    let mut w = Writer::new();
    let mut seq = first_seq;
    let mut next = || {
        let s = seq;
        seq += 1;
        s
    };
    w.begin(BATCH_BEGIN, nl::F_REQUEST, next(), &nfgen(0, 10));
    w.end();
    let table_msg = |w: &mut Writer, kind: u16, flags: u16, seq: u32, comment: Option<&str>| {
        w.begin(SUBSYS | kind, nl::F_REQUEST | nl::F_ACK | flags, seq, &nfgen(FAMILY_INET, 0));
        w.string(TABLE_NAME, table);
        if let Some(comment) = comment {
            w.bytes(TABLE_USERDATA, &comment_tlv(comment));
        }
        w.end();
    };
    table_msg(&mut w, MSG_NEWTABLE, nl::F_CREATE, next(), None);
    table_msg(&mut w, MSG_DELTABLE, 0, next(), None);
    if let Some(ruleset) = ruleset {
        table_msg(&mut w, MSG_NEWTABLE, nl::F_CREATE, next(), Some(&ruleset.comment));
        for set in &ruleset.sets {
            w.begin(SUBSYS | MSG_NEWSET, nl::F_REQUEST | nl::F_ACK | nl::F_CREATE, next(), &nfgen(FAMILY_INET, 0));
            w.string(SET_TABLE, table);
            w.string(SET_NAME, &set.name);
            w.be32(SET_FLAGS, SET_DYNAMIC);
            w.be32(SET_KEY_TYPE, set.key_type);
            w.be32(SET_KEY_LEN, set.key_len());
            w.open(SET_DESC);
            w.be32(SET_DESC_SIZE, set.size);
            w.open(SET_DESC_CONCAT);
            for len in &set.fields {
                w.open(LIST_ELEM);
                w.be32(SET_FIELD_LEN, *len);
                w.close();
            }
            w.close();
            w.close();
            w.be32(SET_ID, set.id);
            w.be64(SET_TIMEOUT, set.timeout_ms);
            w.end();
        }
        for chain in &ruleset.chains {
            w.begin(SUBSYS | MSG_NEWCHAIN, nl::F_REQUEST | nl::F_ACK | nl::F_CREATE, next(), &nfgen(FAMILY_INET, 0));
            w.string(CHAIN_TABLE, table);
            w.string(CHAIN_NAME, &chain.name);
            if let Some((hook, priority, drop)) = chain.base {
                w.open(CHAIN_HOOK);
                w.be32(HOOK_HOOKNUM, hook.value());
                w.be32(HOOK_PRIORITY, u32::from_ne_bytes(priority.to_ne_bytes()));
                w.close();
                w.be32(CHAIN_POLICY, u32::from(!drop));
                w.string(CHAIN_TYPE, "filter");
            }
            w.end();
        }
        for rule in &ruleset.rules {
            w.begin(
                SUBSYS | MSG_NEWRULE,
                nl::F_REQUEST | nl::F_ACK | nl::F_CREATE | nl::F_APPEND,
                next(),
                &nfgen(FAMILY_INET, 0),
            );
            w.string(RULE_TABLE, table);
            w.string(RULE_CHAIN, &rule.chain);
            w.open(RULE_EXPRESSIONS);
            for e in &rule.exprs {
                expr(&mut w, e);
            }
            w.close();
            w.bytes(RULE_USERDATA, &comment_tlv(&rule.comment));
            w.end();
        }
    }
    let end = next();
    w.begin(BATCH_END, nl::F_REQUEST, end, &nfgen(0, 10));
    w.end();
    (w.finish(), end)
}

/// A dump request for one message type in one family, with the table named when the kind filters by it.
#[must_use]
pub fn dump_request(kind: u16, family: u8, seq: u32, table: Option<&str>, set: Option<&str>) -> Vec<u8> {
    let mut w = Writer::new();
    w.begin(SUBSYS | kind, nl::F_REQUEST | nl::F_DUMP, seq, &nfgen(family, 0));
    if let Some(table) = table {
        // NFTA_RULE_TABLE and NFTA_SET_ELEM_LIST_TABLE are both 1.
        w.string(if kind == MSG_GETSETELEM { ELEM_LIST_TABLE } else { RULE_TABLE }, table);
    }
    if let Some(set) = set {
        w.string(ELEM_LIST_SET, set);
    }
    w.end();
    w.finish()
}

/// What a dump message holds, read from its attributes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Dumped {
    /// A table: its name and comment.
    Table {
        /// The name.
        name: String,
        /// The comment, when it has one.
        comment: Option<String>,
    },
    /// A chain: its table and name.
    Chain {
        /// The table.
        table: String,
        /// The name.
        name: String,
    },
    /// A rule: its chain, handle, comment, the packets of its first counter, and its expressions as far as this crate
    /// reads them back.
    Rule {
        /// The chain.
        chain: String,
        /// The handle.
        handle: u64,
        /// The comment.
        comment: Option<String>,
        /// The first counter's packets, when it has one.
        packets: Option<u64>,
        /// The expressions, in order.
        exprs: Vec<Expr>,
    },
    /// The keys of a set's elements.
    Elements(Vec<Vec<u8>>),
}

/// The value of a nested `NFTA_DATA_VALUE`.
fn data_value(attrs: &[(u16, &[u8])], kind: u16) -> Result<Vec<u8>, &'static str> {
    let nested = nl::attrs(nl::find(attrs, kind).unwrap_or_default())?;
    Ok(nl::find(&nested, DATA_VALUE).unwrap_or_default().to_vec())
}

/// One expression read back, in the IR [`expr`] writes. An expression this crate does not write is [`Expr::Other`].
fn decode(name: &str, data: &[(u16, &[u8])]) -> Result<Expr, &'static str> {
    let num = |kind| nl::find(data, kind).and_then(nl::be32).unwrap_or(0);
    Ok(match name {
        "meta" => match num(2) {
            6 => Expr::Meta { key: MetaKey::IIFNAME, dreg: num(1) },
            7 => Expr::Meta { key: MetaKey::OIFNAME, dreg: num(1) },
            15 => Expr::Meta { key: MetaKey::NFPROTO, dreg: num(1) },
            16 => Expr::Meta { key: MetaKey::L4PROTO, dreg: num(1) },
            _ => Expr::Other("meta".to_owned()),
        },
        "cmp" => {
            let op = match num(2) {
                0 => CmpOp::EQ,
                1 => CmpOp::NEQ,
                3 => CmpOp::LTE,
                5 => CmpOp::GTE,
                _ => return Ok(Expr::Other("cmp".to_owned())),
            };
            Expr::Cmp { sreg: num(1), op, data: data_value(data, 3)? }
        }
        "payload" => {
            let base = match num(2) {
                1 => Base::NETWORK,
                2 => Base::TRANSPORT,
                _ => return Ok(Expr::Other("payload".to_owned())),
            };
            Expr::Payload { dreg: num(1), base, offset: num(3), len: num(4) }
        }
        "bitwise" => Expr::Bitwise { reg: num(2), mask: data_value(data, 4)?, xor: data_value(data, 5)? },
        "ct" => {
            let key = match num(2) {
                0 => CtKey::STATE,
                2 => CtKey::STATUS,
                10 => CtKey::PROTOCOL,
                12 => CtKey::PROTO_DST,
                19 => CtKey::SRC_IP,
                21 => CtKey::SRC_IP6,
                _ => return Ok(Expr::Other("ct".to_owned())),
            };
            Expr::Ct { dreg: num(1), key, direction: nl::find(data, 3).and_then(|d| d.first().copied()) }
        }
        "counter" => Expr::Counter,
        "immediate" if num(1) == REG_VERDICT => {
            let nested = nl::attrs(nl::find(data, 2).unwrap_or_default())?;
            let verdict = nl::attrs(nl::find(&nested, DATA_VERDICT).unwrap_or_default())?;
            match nl::find(&verdict, VERDICT_CODE).and_then(nl::be32) {
                Some(1) => Expr::Verdict(Verdict::Accept),
                Some(0) => Expr::Verdict(Verdict::Drop),
                Some(code) if code == u32::from_ne_bytes((-4i32).to_ne_bytes()) => {
                    Expr::Verdict(Verdict::Goto(nl::find(&verdict, VERDICT_CHAIN).and_then(nl::string).unwrap_or_default()))
                }
                _ => Expr::Other("immediate".to_owned()),
            }
        }
        "immediate" => Expr::Immediate { dreg: num(1), data: data_value(data, 2)? },
        other => Expr::Other(other.to_owned()),
    })
}

/// Reads one dump message (after its `nfgenmsg`) of `kind`.
///
/// # Errors
///
/// Malformed attributes.
pub fn parse(kind: u16, payload: &[u8]) -> Result<Option<Dumped>, &'static str> {
    let attrs = nl::attrs(payload.get(4..).ok_or("short nf_tables message")?)?;
    let text = |kind| nl::find(&attrs, kind).and_then(nl::string).unwrap_or_default();
    Ok(match kind & 0xff {
        MSG_NEWTABLE => Some(Dumped::Table {
            name: text(TABLE_NAME),
            comment: nl::find(&attrs, TABLE_USERDATA).and_then(comment_of),
        }),
        MSG_NEWCHAIN => Some(Dumped::Chain { table: text(CHAIN_TABLE), name: text(CHAIN_NAME) }),
        MSG_NEWRULE => {
            let mut packets = None;
            let mut exprs = Vec::new();
            if let Some(list) = nl::find(&attrs, RULE_EXPRESSIONS) {
                for (_, element) in nl::attrs(list)? {
                    let fields = nl::attrs(element)?;
                    let name = nl::find(&fields, EXPR_NAME).and_then(nl::string).unwrap_or_default();
                    let data = nl::attrs(nl::find(&fields, EXPR_DATA).unwrap_or_default())?;
                    if name == "counter" && packets.is_none() {
                        packets = nl::find(&data, 2).and_then(nl::be64);
                    }
                    exprs.push(decode(&name, &data)?);
                }
            }
            Some(Dumped::Rule {
                chain: text(RULE_CHAIN),
                handle: nl::find(&attrs, RULE_HANDLE).and_then(nl::be64).unwrap_or(0),
                comment: nl::find(&attrs, RULE_USERDATA).and_then(comment_of),
                packets,
                exprs,
            })
        }
        k if k == MSG_GETSETELEM - 1 => {
            // NFT_MSG_NEWSETELEM (12) answers a GETSETELEM dump.
            let mut keys = Vec::new();
            if let Some(list) = nl::find(&attrs, ELEM_LIST_ELEMENTS) {
                for (_, element) in nl::attrs(list)? {
                    let fields = nl::attrs(element)?;
                    if let Some(key) = nl::find(&fields, ELEM_KEY) {
                        if let Some(value) = nl::find(&nl::attrs(key)?, DATA_VALUE) {
                            keys.push(value.to_vec());
                        }
                    }
                }
            }
            Some(Dumped::Elements(keys))
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_comment_round_trips_through_the_tlv() {
        assert_eq!(comment_tlv("ab"), vec![0, 3, b'a', b'b', 0]);
        assert_eq!(comment_of(&comment_tlv("orbit:x")).as_deref(), Some("orbit:x"));
        // Another TLV before the comment is skipped; a truncated one ends the walk.
        assert_eq!(comment_of(&[1, 1, 9, 0, 2, b'z', 0]).as_deref(), Some("z"));
        assert_eq!(comment_of(&[0, 9, b'a']), None);
    }

    #[test]
    fn the_batch_adds_deletes_and_adds_the_table_between_begin_and_end() {
        let ruleset = Ruleset {
            table: "t".into(),
            comment: "c".into(),
            chains: vec![Chain { name: "input".into(), base: Some((Hook::INPUT, 0, true)) }],
            sets: vec![],
            rules: vec![Rule { chain: "input".into(), comment: "r".into(), exprs: vec![Expr::Verdict(Verdict::Accept)] }],
        };
        let (buf, end) = replace_batch("t", Some(&ruleset), 100);
        let kinds: Vec<_> = nl::messages(&buf).unwrap().iter().map(|m| (m.kind, m.seq)).collect();
        assert_eq!(
            kinds,
            vec![
                (BATCH_BEGIN, 100),
                (SUBSYS | MSG_NEWTABLE, 101),
                (SUBSYS | MSG_DELTABLE, 102),
                (SUBSYS | MSG_NEWTABLE, 103),
                (SUBSYS | MSG_NEWCHAIN, 104),
                (SUBSYS | MSG_NEWRULE, 105),
                (BATCH_END, 106),
            ]
        );
        assert_eq!(end, 106);
        let (delete, _) = replace_batch("t", None, 1);
        assert_eq!(nl::messages(&delete).unwrap().len(), 4, "begin, add, delete, end");
    }

    #[test]
    fn a_chain_carries_its_hook_signed_priority_and_policy() {
        let ruleset = Ruleset {
            table: "t".into(),
            comment: "c".into(),
            chains: vec![Chain { name: "forward".into(), base: Some((Hook::FORWARD, -1, true)) }],
            ..Ruleset::default()
        };
        let (buf, _) = replace_batch("t", Some(&ruleset), 1);
        let messages = nl::messages(&buf).unwrap();
        let attrs = nl::attrs(&messages[4].payload[4..]).unwrap();
        let hook = nl::attrs(nl::find(&attrs, CHAIN_HOOK).unwrap()).unwrap();
        assert_eq!(nl::find(&hook, HOOK_HOOKNUM), Some(&2u32.to_be_bytes()[..]));
        assert_eq!(nl::find(&hook, HOOK_PRIORITY), Some(&u32::MAX.to_be_bytes()[..]));
        assert_eq!(nl::find(&attrs, CHAIN_POLICY), Some(&0u32.to_be_bytes()[..]), "NF_DROP");
        assert_eq!(nl::find(&attrs, CHAIN_TYPE), Some(&b"filter\0"[..]));
    }

    #[test]
    fn a_set_key_pads_each_field_to_four_bytes() {
        let set = Set { name: "s".into(), id: 1, key_type: 0, fields: vec![16, 4, 1, 2], size: 1, timeout_ms: 1 };
        assert_eq!(set.key_len(), 28);
    }

    #[test]
    fn a_rule_dump_gives_its_comment_handle_and_counter() {
        // Build a NEWRULE as the kernel would send it: nfgenmsg, then attributes.
        let mut w = Writer::new();
        w.begin(SUBSYS | MSG_NEWRULE, 0, 1, &nfgen(FAMILY_INET, 0));
        w.string(RULE_TABLE, "t");
        w.string(RULE_CHAIN, "input");
        w.be64(RULE_HANDLE, 42);
        w.open(RULE_EXPRESSIONS);
        w.open(LIST_ELEM);
        w.string(EXPR_NAME, "counter");
        w.open(EXPR_DATA);
        w.be64(1, 999);
        w.be64(2, 7);
        w.close();
        w.close();
        w.close();
        w.bytes(RULE_USERDATA, &comment_tlv("orbit:x"));
        w.end();
        let buf = w.finish();
        let message = &nl::messages(&buf).unwrap()[0];
        assert_eq!(
            parse(message.kind, message.payload).unwrap(),
            Some(Dumped::Rule { chain: "input".into(), handle: 42, comment: Some("orbit:x".into()), packets: Some(7), exprs: vec![Expr::Counter] })
        );
    }
}
