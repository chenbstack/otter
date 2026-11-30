//! 只读的最小 SQLite 解析:够读 1Panel 的几张表(决策 0018),不引 C 库。
//! 只认 UTF-8 的 rowid 表(b-tree 叶/内部页、溢出页),并套用同目录 `<db>-wal` 里已提交的帧;
//! 不写、不加锁、不检查点,所以不会动 1Panel 的数据。
use crate::util::*;
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Val {
    pub fn text(&self) -> String {
        match self {
            Val::Text(s) => s.clone(),
            Val::Int(n) => n.to_string(),
            Val::Real(f) => f.to_string(),
            _ => String::new(),
        }
    }
    pub fn int(&self) -> i64 {
        match self {
            Val::Int(n) => *n,
            Val::Text(s) => s.trim().parse().unwrap_or(0),
            _ => 0,
        }
    }
}

pub struct Db {
    data: Vec<u8>,
    page_size: usize,
    usable: usize,
    wal: HashMap<u32, Vec<u8>>,
}

pub struct Table {
    pub cols: Vec<String>,
    pub rows: Vec<Vec<Val>>,
}

impl Table {
    /// 按列名取一行里的值;没有这一列返回 Null
    pub fn get<'a>(&self, row: &'a [Val], col: &str) -> &'a Val {
        static NULL: Val = Val::Null;
        self.cols.iter().position(|c| c == col).and_then(|i| row.get(i)).unwrap_or(&NULL)
    }
}

fn bad(m: &str) -> Fail {
    op(format!("数据库文件读不了:{m}"))
}

fn be32(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn varint(b: &[u8], mut o: usize) -> R<(u64, usize)> {
    let mut v: u64 = 0;
    for i in 0..9 {
        let x = *b.get(o).ok_or_else(|| bad("varint 越界"))?;
        o += 1;
        if i == 8 {
            return Ok(((v << 8) | x as u64, o));
        }
        v = (v << 7) | (x & 0x7f) as u64;
        if x & 0x80 == 0 {
            return Ok((v, o));
        }
    }
    unreachable!()
}

impl Db {
    pub fn open(path: &Path) -> R<Db> {
        let data = std::fs::read(path).map_err(|e| op(format!("读不了 {}: {e}", path.display())))?;
        let mut wal_path = path.as_os_str().to_owned();
        wal_path.push("-wal");
        let wal = std::fs::read(&wal_path).ok();
        Db::from_bytes(data, wal)
    }

    pub fn from_bytes(data: Vec<u8>, wal: Option<Vec<u8>>) -> R<Db> {
        if data.len() < 100 || &data[..16] != b"SQLite format 3\0" {
            return Err(bad("不是 SQLite 文件"));
        }
        let ps = u16::from_be_bytes([data[16], data[17]]) as usize;
        let page_size = if ps == 1 { 65536 } else { ps };
        if page_size < 512 || !page_size.is_power_of_two() {
            return Err(bad("页大小不对"));
        }
        if be32(&data, 56) > 1 {
            return Err(bad("不是 UTF-8 编码"));
        }
        let usable = page_size - data[20] as usize;
        let mut db = Db { data, page_size, usable, wal: HashMap::new() };
        if let Some(w) = wal {
            db.apply_wal(&w);
        }
        Ok(db)
    }

    /// 只套用最后一个提交帧之前、盐值匹配的帧
    fn apply_wal(&mut self, w: &[u8]) {
        if w.len() < 32 || !matches!(be32(w, 0), 0x377f0682 | 0x377f0683) || be32(w, 8) as usize != self.page_size {
            return;
        }
        let (s1, s2) = (be32(w, 16), be32(w, 20));
        let fsize = 24 + self.page_size;
        let mut pending: Vec<(u32, Vec<u8>)> = vec![];
        let mut o = 32;
        while o + fsize <= w.len() {
            if be32(w, o + 8) != s1 || be32(w, o + 12) != s2 {
                break;
            }
            pending.push((be32(w, o), w[o + 24..o + fsize].to_vec()));
            if be32(w, o + 4) != 0 {
                for (n, p) in pending.drain(..) {
                    self.wal.insert(n, p);
                }
            }
            o += fsize;
        }
    }

    fn page(&self, n: u32) -> R<&[u8]> {
        if let Some(p) = self.wal.get(&n) {
            return Ok(p);
        }
        let o = (n as usize).checked_sub(1).ok_or_else(|| bad("页号为 0"))? * self.page_size;
        self.data.get(o..o + self.page_size).ok_or_else(|| bad("页号越界"))
    }

    /// 读出整张表(按根页遍历 b-tree),每行附带 rowid
    fn scan(&self, root: u32) -> R<Vec<(i64, Vec<Val>)>> {
        let mut out = vec![];
        self.walk(root, &mut out, 0)?;
        Ok(out)
    }

    fn walk(&self, n: u32, out: &mut Vec<(i64, Vec<Val>)>, depth: u32) -> R<()> {
        if depth > 32 {
            return Err(bad("b-tree 太深"));
        }
        let p = self.page(n)?;
        let h = if n == 1 { 100 } else { 0 };
        let kind = p[h];
        let cells = u16::from_be_bytes([p[h + 3], p[h + 4]]) as usize;
        match kind {
            0x05 => {
                let ptrs = h + 12;
                for i in 0..cells {
                    let c = u16::from_be_bytes([p[ptrs + 2 * i], p[ptrs + 2 * i + 1]]) as usize;
                    self.walk(be32(p, c), out, depth + 1)?;
                }
                self.walk(be32(p, h + 8), out, depth + 1)
            }
            0x0d => {
                let ptrs = h + 8;
                for i in 0..cells {
                    let c = u16::from_be_bytes([p[ptrs + 2 * i], p[ptrs + 2 * i + 1]]) as usize;
                    let (plen, o) = varint(p, c)?;
                    let (rowid, o) = varint(p, o)?;
                    let payload = self.payload(p, o, plen as usize)?;
                    out.push((rowid as i64, record(&payload)?));
                }
                Ok(())
            }
            _ => Err(bad("不认识的页类型(只支持普通表)")),
        }
    }

    fn payload(&self, p: &[u8], o: usize, total: usize) -> R<Vec<u8>> {
        let u = self.usable;
        let x = u - 35;
        if total <= x {
            return p.get(o..o + total).map(<[u8]>::to_vec).ok_or_else(|| bad("记录越界"));
        }
        let m = (u - 12) * 32 / 255 - 23;
        let k = m + (total - m) % (u - 4);
        let local = if k <= x { k } else { m };
        let mut v = p.get(o..o + local).ok_or_else(|| bad("记录越界"))?.to_vec();
        let mut next = be32(p, o + local);
        while v.len() < total && next != 0 {
            let q = self.page(next)?;
            let take = (total - v.len()).min(u - 4);
            v.extend_from_slice(&q[4..4 + take]);
            next = be32(q, 0);
        }
        if v.len() != total {
            return Err(bad("溢出页链断了"));
        }
        Ok(v)
    }

    /// 读一张表;列名从 `CREATE TABLE` 语句里取,rowid 别名列(`id integer primary key`)补成 rowid
    pub fn table(&self, name: &str) -> R<Option<Table>> {
        for (_, r) in self.scan(1)? {
            if r.len() >= 5 && r[0].text() == "table" && r[1].text() == name {
                let cols = columns(&r[4].text());
                let alias = pk_alias(&r[4].text());
                let rows = self
                    .scan(r[3].int() as u32)?
                    .into_iter()
                    .map(|(id, mut row)| {
                        if let Some(i) = alias.as_ref().and_then(|a| cols.iter().position(|c| c == a)) {
                            if row.get(i) == Some(&Val::Null) {
                                row[i] = Val::Int(id);
                            }
                        }
                        row
                    })
                    .collect();
                return Ok(Some(Table { cols, rows }));
            }
        }
        Ok(None)
    }
}

fn record(b: &[u8]) -> R<Vec<Val>> {
    let (hlen, mut o) = varint(b, 0)?;
    let hlen = hlen as usize;
    let mut types = vec![];
    while o < hlen {
        let (t, n) = varint(b, o)?;
        types.push(t);
        o = n;
    }
    let mut pos = hlen;
    let mut vals = vec![];
    for t in types {
        let take = |pos: &mut usize, n: usize| -> R<&[u8]> {
            let s = b.get(*pos..*pos + n).ok_or_else(|| bad("字段越界"))?;
            *pos += n;
            Ok(s)
        };
        let int = |s: &[u8]| s.iter().fold(if s.first().is_some_and(|x| x & 0x80 != 0) { -1i64 } else { 0 }, |a, x| (a << 8) | *x as i64);
        vals.push(match t {
            0 => Val::Null,
            1 => Val::Int(int(take(&mut pos, 1)?)),
            2 => Val::Int(int(take(&mut pos, 2)?)),
            3 => Val::Int(int(take(&mut pos, 3)?)),
            4 => Val::Int(int(take(&mut pos, 4)?)),
            5 => Val::Int(int(take(&mut pos, 6)?)),
            6 => Val::Int(int(take(&mut pos, 8)?)),
            7 => Val::Real(f64::from_be_bytes(take(&mut pos, 8)?.try_into().unwrap())),
            8 => Val::Int(0),
            9 => Val::Int(1),
            10 | 11 => return Err(bad("保留的字段类型")),
            n if n % 2 == 0 => Val::Blob(take(&mut pos, (n as usize - 12) / 2)?.to_vec()),
            n => Val::Text(String::from_utf8_lossy(take(&mut pos, (n as usize - 13) / 2)?).into_owned()),
        });
    }
    Ok(vals)
}

/// 切开 `CREATE TABLE t (...)` 括号里顶层逗号分隔的定义
fn defs(sql: &str) -> Vec<String> {
    let (Some(a), Some(b)) = (sql.find('('), sql.rfind(')')) else { return vec![] };
    let (mut out, mut cur, mut depth, mut quote) = (vec![], String::new(), 0, None::<char>);
    for ch in sql[a + 1..b].chars() {
        match ch {
            q if Some(q) == quote => quote = None,
            '\'' | '"' | '`' if quote.is_none() => quote = Some(ch),
            _ if quote.is_some() => {}
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth == 0 => {
                out.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(ch);
    }
    out.push(cur);
    out.into_iter().map(|d| d.trim().to_string()).filter(|d| !d.is_empty()).collect()
}

fn ident(s: &str) -> String {
    let s = s.trim();
    let first = s.chars().next().unwrap_or(' ');
    if matches!(first, '`' | '"' | '[') {
        let close = if first == '[' { ']' } else { first };
        return s[1..].split(close).next().unwrap_or("").to_string();
    }
    s.split_whitespace().next().unwrap_or("").to_string()
}

fn is_constraint(d: &str) -> bool {
    let w = d.split_whitespace().next().unwrap_or("").to_uppercase();
    matches!(w.as_str(), "PRIMARY" | "CONSTRAINT" | "UNIQUE" | "FOREIGN" | "CHECK")
}

pub fn columns(sql: &str) -> Vec<String> {
    defs(sql).iter().filter(|d| !is_constraint(d)).map(|d| ident(d)).collect()
}

/// `INTEGER PRIMARY KEY` 的列是 rowid 别名,记录里存 NULL
fn pk_alias(sql: &str) -> Option<String> {
    for d in defs(sql) {
        let u = d.to_uppercase();
        if !is_constraint(&d) && u.contains("INTEGER") && u.contains("PRIMARY KEY") {
            return Some(ident(&d));
        }
        // 表级 PRIMARY KEY (`id`) 且该列是 integer:gorm 的写法
        if u.starts_with("PRIMARY KEY") {
            let col = d[d.find('(')? + 1..d.rfind(')')?].split(',').collect::<Vec<_>>();
            if col.len() == 1 {
                let c = ident(col[0]);
                let is_int = defs(sql).iter().any(|x| !is_constraint(x) && ident(x) == c && x.to_uppercase().contains("INTEGER"));
                if is_int {
                    return Some(c);
                }
            }
        }
    }
    None
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// 手工拼一个单页 SQLite 库:`sqlite_master` 一行,表 `t` 一页(叶子)
    pub fn tiny_db(rows: &[(i64, Vec<Val>)], sql: &str) -> Vec<u8> {
        tiny_db_as("t", rows, sql)
    }

    pub fn tiny_db_as(name: &str, rows: &[(i64, Vec<Val>)], sql: &str) -> Vec<u8> {
        const PS: usize = 4096;
        let mut db = vec![0u8; PS * 2];
        db[..16].copy_from_slice(b"SQLite format 3\0");
        db[16..18].copy_from_slice(&(PS as u16).to_be_bytes());
        db[18] = 1;
        db[19] = 1;
        db[21..24].copy_from_slice(&[64, 32, 32]);
        db[28..32].copy_from_slice(&2u32.to_be_bytes());
        db[56..60].copy_from_slice(&1u32.to_be_bytes());
        leaf(&mut db[..PS], 100, &[(1, rec(&[Val::Text("table".into()), Val::Text(name.into()), Val::Text(name.into()), Val::Int(2), Val::Text(sql.into())]))]);
        leaf(&mut db[PS..], 0, &rows.iter().map(|(id, v)| (*id, rec(v))).collect::<Vec<_>>());
        db
    }

    fn put_varint(out: &mut Vec<u8>, v: u64) {
        let mut bytes = vec![(v & 0x7f) as u8];
        let mut v = v >> 7;
        while v > 0 {
            bytes.push((v & 0x7f) as u8 | 0x80);
            v >>= 7;
        }
        bytes.reverse();
        out.extend(bytes);
    }

    fn rec(vals: &[Val]) -> Vec<u8> {
        let (mut hdr, mut body) = (vec![], vec![]);
        for v in vals {
            match v {
                Val::Null => put_varint(&mut hdr, 0),
                Val::Int(n) => {
                    put_varint(&mut hdr, 6);
                    body.extend(n.to_be_bytes());
                }
                Val::Text(s) => {
                    put_varint(&mut hdr, 13 + 2 * s.len() as u64);
                    body.extend(s.as_bytes());
                }
                _ => unreachable!(),
            }
        }
        let mut out = vec![];
        put_varint(&mut out, hdr.len() as u64 + 1);
        out.extend(hdr);
        out.extend(body);
        out
    }

    fn leaf(page: &mut [u8], h: usize, cells: &[(i64, Vec<u8>)]) {
        page[h] = 0x0d;
        page[h + 3..h + 5].copy_from_slice(&(cells.len() as u16).to_be_bytes());
        let mut end = page.len();
        for (i, (id, payload)) in cells.iter().enumerate() {
            let mut c = vec![];
            put_varint(&mut c, payload.len() as u64);
            put_varint(&mut c, *id as u64);
            c.extend(payload);
            end -= c.len();
            page[end..end + c.len()].copy_from_slice(&c);
            page[h + 8 + 2 * i..h + 10 + 2 * i].copy_from_slice(&(end as u16).to_be_bytes());
        }
        page[h + 5..h + 7].copy_from_slice(&(end as u16).to_be_bytes());
    }

    #[test]
    fn reads_rows_and_rowid_alias() {
        let sql = "CREATE TABLE `t` (`id` integer,`name` text,`n` integer,PRIMARY KEY (`id`))";
        let db = tiny_db(&[(1, vec![Val::Null, Val::Text("甲".into()), Val::Int(-5)]), (2, vec![Val::Null, Val::Text("b".into()), Val::Int(300)])], sql);
        let d = Db::from_bytes(db, None).unwrap();
        let t = d.table("t").unwrap().unwrap();
        assert_eq!(t.cols, ["id", "name", "n"]);
        assert_eq!(t.rows.len(), 2);
        assert_eq!(t.get(&t.rows[0], "id"), &Val::Int(1));
        assert_eq!(t.get(&t.rows[0], "name").text(), "甲");
        assert_eq!(t.get(&t.rows[0], "n").int(), -5);
        assert_eq!(t.get(&t.rows[1], "n").int(), 300);
        assert_eq!(t.get(&t.rows[1], "nope"), &Val::Null);
        assert!(d.table("missing").unwrap().is_none());
    }

    #[test]
    fn wal_frames_override_pages_only_when_committed() {
        let sql = "CREATE TABLE t (id integer primary key, v text)";
        let db = tiny_db(&[(1, vec![Val::Null, Val::Text("old".into())])], sql);
        let newer = tiny_db(&[(1, vec![Val::Null, Val::Text("new".into())]), (2, vec![Val::Null, Val::Text("more".into())])], sql);
        let mut w = vec![0u8; 32];
        w[..4].copy_from_slice(&0x377f0682u32.to_be_bytes());
        w[8..12].copy_from_slice(&4096u32.to_be_bytes());
        w[16..20].copy_from_slice(&7u32.to_be_bytes());
        w[20..24].copy_from_slice(&9u32.to_be_bytes());
        let frame = |pg: u32, commit: u32, page: &[u8]| {
            let mut f = vec![0u8; 24];
            f[..4].copy_from_slice(&pg.to_be_bytes());
            f[4..8].copy_from_slice(&commit.to_be_bytes());
            f[8..12].copy_from_slice(&7u32.to_be_bytes());
            f[12..16].copy_from_slice(&9u32.to_be_bytes());
            f.extend_from_slice(page);
            f
        };
        // 未提交的帧(commit=0)不能生效
        let mut uncommitted = w.clone();
        uncommitted.extend(frame(2, 0, &newer[4096..]));
        let d = Db::from_bytes(db.clone(), Some(uncommitted)).unwrap();
        assert_eq!(d.table("t").unwrap().unwrap().rows.len(), 1);
        let mut committed = w.clone();
        committed.extend(frame(2, 2, &newer[4096..]));
        let d = Db::from_bytes(db, Some(committed)).unwrap();
        let t = d.table("t").unwrap().unwrap();
        assert_eq!(t.rows.len(), 2);
        assert_eq!(t.get(&t.rows[0], "v").text(), "new");
    }

    /// python3 的 sqlite3 生成(gorm 风格建表,含 300 行触发内部页、一条 20KB 文本触发溢出页、WAL 里一次提交)
    #[test]
    fn reads_real_sqlite_with_interior_and_overflow_pages() {
        let d = Db::open(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/gorm.db"))).unwrap();
        let t = d.table("website_dns_accounts").unwrap().unwrap();
        assert_eq!(t.rows.len(), 301);
        let last = t.rows.last().unwrap();
        assert_eq!(t.get(last, "id").int(), 301);
        assert_eq!(t.get(last, "name").text().len(), 20000);
        assert_eq!(t.get(&t.rows[0], "name").text(), "账号0");
        assert_eq!(t.get(&t.rows[0], "authorization").text(), r#"{"apiKey":"k0"}"#);
        // WAL 里最后提交的修改
        assert_eq!(t.get(&t.rows[1], "type").text(), "FromWal");
    }

    #[test]
    fn rejects_non_sqlite() {
        assert!(Db::from_bytes(vec![0; 200], None).is_err());
    }

    #[test]
    fn column_parsing() {
        let sql = "CREATE TABLE `a` (`id` integer,`x` text DEFAULT 'a,b',\"y\" numeric(10,2),PRIMARY KEY (`id`),CONSTRAINT `c` UNIQUE (`x`))";
        assert_eq!(columns(sql), ["id", "x", "y"]);
        assert_eq!(pk_alias(sql).as_deref(), Some("id"));
    }
}
