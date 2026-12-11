//! NIBArchive, the binary nib format of Apple's ibtool for UIKit: a 50-byte header, then the object, key, value and
//! class tables back to back (varints are 7-bit little-endian chunks with the stop bit on the last byte). Object
//! graphs are built here in Apple's creation order and serialized with the key table in __NSSetM order (keyorder.rs).
use super::keyorder;
use std::ops::Range;

const MAGIC: &[u8] = b"NIBArchive";

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    I8(i64),
    I16(i64),
    I32(i64),
    I64(i64),
    True,
    False,
    F32(f32),
    F64(f64),
    Data(Vec<u8>),
    Nil,
    Ref(usize),
}

impl Val {
    fn tag(&self) -> u8 {
        match self {
            Val::I8(_) => 0,
            Val::I16(_) => 1,
            Val::I32(_) => 2,
            Val::I64(_) => 3,
            Val::True => 4,
            Val::False => 5,
            Val::F32(_) => 6,
            Val::F64(_) => 7,
            Val::Data(_) => 8,
            Val::Nil => 9,
            Val::Ref(_) => 10,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Value {
    pub key: usize,
    pub val: Val,
}

#[derive(Debug, Clone)]
pub struct Object {
    pub class: usize,
    pub values: Range<usize>,
}

#[derive(Debug, Default)]
pub struct Archive {
    pub version: u32,
    pub minor: u32,
    pub keys: Vec<String>,
    /// raw class name (with its NUL) and the superclass entries
    pub classes: Vec<(Vec<u8>, Vec<u32>)>,
    pub objects: Vec<Object>,
    pub values: Vec<Value>,
}

fn vint(mut v: usize, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b | 0x80);
            return;
        }
        out.push(b);
    }
}

impl Archive {
    pub fn class_of(&self, obj: usize) -> String {
        let name = &self.classes[self.objects[obj].class].0;
        String::from_utf8_lossy(name.strip_suffix(b"\0").unwrap_or(name)).into_owned()
    }

    /// The file bytes (iOS nibs end in "LNE\0"); Err when an integer does not fit its width
    pub fn encode(&self, trailer: &[u8]) -> Result<Vec<u8>, String> {
        let mut objs = vec![];
        for o in &self.objects {
            vint(o.class, &mut objs);
            vint(o.values.start, &mut objs);
            vint(o.values.len(), &mut objs);
        }
        let mut keys = vec![];
        for k in &self.keys {
            vint(k.len(), &mut keys);
            keys.extend(k.as_bytes());
        }
        let mut vals = vec![];
        for v in &self.values {
            vint(v.key, &mut vals);
            vals.push(v.val.tag());
            let fits = |i: i64, bits: u32| i >= -(1 << (bits - 1)) && i < (1 << (bits - 1));
            match &v.val {
                Val::I8(i) if fits(*i, 8) => vals.push(*i as i8 as u8),
                Val::I16(i) if fits(*i, 16) => vals.extend((*i as i16).to_le_bytes()),
                Val::I32(i) if fits(*i, 32) => vals.extend((*i as i32).to_le_bytes()),
                Val::I64(i) => vals.extend(i.to_le_bytes()),
                Val::I8(i) | Val::I16(i) | Val::I32(i) => return Err(format!("integer {i} out of range for its width")),
                Val::F32(f) => vals.extend(f.to_le_bytes()),
                Val::F64(f) => vals.extend(f.to_le_bytes()),
                Val::Data(d) => {
                    vint(d.len(), &mut vals);
                    vals.extend(d);
                }
                Val::Ref(r) => vals.extend((*r as u32).to_le_bytes()),
                Val::True | Val::False | Val::Nil => {}
            }
        }
        let mut cls = vec![];
        for (name, extras) in &self.classes {
            vint(name.len(), &mut cls);
            vint(extras.len(), &mut cls);
            extras.iter().for_each(|e| cls.extend(e.to_le_bytes()));
            cls.extend(name);
        }
        let mut out = MAGIC.to_vec();
        let mut off = 50u32;
        for x in [self.version, self.minor] {
            out.extend(x.to_le_bytes());
        }
        for (count, len) in [(self.objects.len(), objs.len()), (self.keys.len(), keys.len()), (self.values.len(), vals.len()), (self.classes.len(), cls.len())] {
            out.extend((count as u32).to_le_bytes());
            out.extend(off.to_le_bytes());
            off += len as u32;
        }
        for part in [objs, keys, vals, cls] {
            out.extend(part);
        }
        out.extend(trailer);
        Ok(out)
    }

    /// Reads a NIBArchive (golden corpus checks and top-level barButtonItem injection)
    pub fn parse(buf: &[u8]) -> Result<Archive, String> {
        if buf.len() < 50 || &buf[..10] != MAGIC {
            return Err("not a NIBArchive".into());
        }
        let u32_at = |p: usize| buf.get(p..p + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).ok_or("truncated");
        let mut h = (0..10).map(|i| u32_at(10 + 4 * i).map(|v| v as usize));
        let mut next = || h.next().unwrap();
        let mut a = Archive { version: next()? as u32, minor: next()? as u32, ..Default::default() };
        let (oc, oo, kc, ko, vc, vo, cc, co) = (next()?, next()?, next()?, next()?, next()?, next()?, next()?, next()?);
        let mut pos;
        let vi = |pos: &mut usize| -> Result<usize, String> {
            let (mut r, mut s) = (0usize, 0);
            loop {
                let b = *buf.get(*pos).ok_or("truncated")?;
                *pos += 1;
                r |= ((b & 0x7F) as usize) << s;
                s += 7;
                if b & 0x80 != 0 {
                    return Ok(r);
                }
            }
        };
        let take = |pos: &mut usize, n: usize| -> Result<&[u8], String> {
            let b = buf.get(*pos..*pos + n).ok_or("truncated")?;
            *pos += n;
            Ok(b)
        };
        pos = ko;
        for _ in 0..kc {
            let n = vi(&mut pos)?;
            a.keys.push(String::from_utf8_lossy(take(&mut pos, n)?).into_owned());
        }
        pos = co;
        for _ in 0..cc {
            let n = vi(&mut pos)?;
            let ne = vi(&mut pos)?;
            let extras = (0..ne).map(|_| take(&mut pos, 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))).collect::<Result<_, _>>()?;
            a.classes.push((take(&mut pos, n)?.to_vec(), extras));
        }
        pos = oo;
        for _ in 0..oc {
            let (c, s, n) = (vi(&mut pos)?, vi(&mut pos)?, vi(&mut pos)?);
            a.objects.push(Object { class: c, values: s..s + n });
        }
        pos = vo;
        for _ in 0..vc {
            let key = vi(&mut pos)?;
            let t = take(&mut pos, 1)?[0];
            let mut le = |n: usize| -> Result<[u8; 8], String> {
                let mut b = [0u8; 8];
                b[..n].copy_from_slice(take(&mut pos, n)?);
                Ok(b)
            };
            let val = match t {
                0 => Val::I8(le(1)?[0] as i8 as i64),
                1 => Val::I16(i16::from_le_bytes(le(2)?[..2].try_into().unwrap()) as i64),
                2 => Val::I32(i32::from_le_bytes(le(4)?[..4].try_into().unwrap()) as i64),
                3 => Val::I64(i64::from_le_bytes(le(8)?)),
                4 => Val::True,
                5 => Val::False,
                6 => Val::F32(f32::from_le_bytes(le(4)?[..4].try_into().unwrap())),
                7 => Val::F64(f64::from_le_bytes(le(8)?)),
                8 => {
                    let n = vi(&mut pos)?;
                    Val::Data(take(&mut pos, n)?.to_vec())
                }
                9 => Val::Nil,
                10 => Val::Ref(u32::from_le_bytes(le(4)?[..4].try_into().unwrap()) as usize),
                t => return Err(format!("unknown value type {t}")),
            };
            a.values.push(Value { key, val });
        }
        Ok(a)
    }
}

/// One object of a graph under construction: its class and its values in Apple's order
#[derive(Debug, Clone)]
pub struct Obj {
    pub cls: &'static str,
    pub values: Vec<(String, Val)>,
}

/// Serializes a built graph (object 0 is the root): values flattened in object order, classes in first-use order plus
/// the superclass entries Apple adds for some of them, keys in __NSSetM order; iOS nibs end in "LNE\0", macOS ones in
/// nothing
pub fn finalize(objects: &[Obj], trailer: &[u8]) -> Result<Vec<u8>, String> {
    const SUPER: [(&str, &str); 5] =
        [("UIColor", "NSColor"), ("UIFont", "NSFont"), ("UITableViewCellContentView", "UIView"), ("_UILayoutGuide", "UIView"), ("_UILayoutSupportConstraint", "NSLayoutConstraint")];
    let sup = |c: &str| SUPER.iter().find(|(k, _)| *k == c).map(|(_, s)| *s);
    let mut keys: Vec<String> = vec![];
    let mut classes: Vec<&str> = vec![];
    let mut a = Archive { version: 1, minor: 10, ..Default::default() };
    for o in objects {
        let start = a.values.len();
        for (k, v) in &o.values {
            let ki = keys.iter().position(|x| x == k).unwrap_or_else(|| {
                keys.push(k.clone());
                keys.len() - 1
            });
            a.values.push(Value { key: ki, val: v.clone() });
        }
        if !classes.contains(&o.cls) {
            classes.push(o.cls);
        }
        let class = classes.iter().position(|c| *c == o.cls).unwrap();
        a.objects.push(Object { class, values: start..a.values.len() });
    }
    let mut extra: Vec<&str> = classes.iter().filter_map(|c| sup(c)).filter(|s| !classes.contains(s)).collect();
    extra.sort();
    extra.dedup();
    classes.extend(extra);
    a.classes = classes.iter().map(|c| ([c.as_bytes(), b"\0"].concat(), sup(c).map(|s| vec![classes.iter().position(|x| *x == s).unwrap() as u32]).unwrap_or_default())).collect();
    a.keys = keys;
    let order = keyorder::key_order(&keyorder::first_use_order(&a));
    let remap: Vec<usize> = a.keys.iter().map(|k| order.iter().position(|o| o == k).unwrap()).collect();
    for v in &mut a.values {
        v.key = remap[v.key];
    }
    a.keys = order;
    a.encode(trailer)
}
