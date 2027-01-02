//! NSKeyedArchiver's binary plist, for the XCTestConfiguration a test process reads and the result bundle's coverage
//! report (XCTHCodeCoverage): objects in $objects in the order they are met, each class chain once.
use plist::{Dictionary, Uid, Value};

/// A value to archive
#[derive(Clone, Debug)]
pub enum Ns {
    /// nil ($null)
    Null,
    /// inline in its object's field (never an object of its own)
    Bool(bool),
    Int(i64),
    Real(f64),
    Str(String),
    /// an NSNumber archived as an object (encodeObject:)
    Num(i64),
    /// NSMutableData
    Data(Vec<u8>),
    Url(String),
    Uuid(String),
    Array(Vec<Ns>),
    MutArray(Vec<Ns>),
    Set(Vec<Ns>),
    Dict(Vec<(String, Ns)>),
    MutDict(Vec<(String, Ns)>),
    /// an object of a class (its chain, most derived first) with its keyed fields
    Obj(&'static [&'static str], Vec<(&'static str, Ns)>),
}

impl From<&str> for Ns {
    fn from(s: &str) -> Ns {
        Ns::Str(s.into())
    }
}

impl From<String> for Ns {
    fn from(s: String) -> Ns {
        Ns::Str(s)
    }
}

impl<T: Into<Ns>> From<Option<T>> for Ns {
    fn from(o: Option<T>) -> Ns {
        o.map_or(Ns::Null, Into::into)
    }
}

struct Archiver {
    objs: Vec<Value>,
    classes: Vec<(Vec<&'static str>, u64)>,
}

impl Archiver {
    fn class(&mut self, chain: &[&'static str]) -> Value {
        if let Some((_, u)) = self.classes.iter().find(|(c, _)| c == chain) {
            return Value::Uid(Uid::new(*u));
        }
        let mut d = Dictionary::new();
        d.insert("$classes".into(), Value::Array(chain.iter().map(|c| Value::String((*c).into())).collect()));
        d.insert("$classname".into(), Value::String(chain[0].into()));
        self.objs.push(Value::Dictionary(d));
        let u = self.objs.len() as u64 - 1;
        self.classes.push((chain.to_vec(), u));
        Value::Uid(Uid::new(u))
    }

    /// a field's value: inline for numbers and booleans, else an object's UID
    fn field(&mut self, v: &Ns) -> Value {
        match v {
            Ns::Null => Value::Uid(Uid::new(0)),
            Ns::Bool(b) => Value::Boolean(*b),
            Ns::Int(n) => Value::Integer((*n).into()),
            Ns::Real(x) => Value::Real(*x),
            v => self.obj(v),
        }
    }

    /// a collection's member: always an object (an NSNumber for a number)
    fn item(&mut self, v: &Ns) -> Value {
        let x = self.field(v);
        if !matches!(v, Ns::Bool(_) | Ns::Int(_) | Ns::Real(_)) {
            return x;
        }
        self.objs.push(x);
        Value::Uid(Uid::new(self.objs.len() as u64 - 1))
    }

    fn obj(&mut self, v: &Ns) -> Value {
        let k = self.objs.len();
        self.objs.push(Value::Boolean(false));
        let mut d = Dictionary::new();
        let x = match v {
            Ns::Str(s) => Value::String(s.clone()),
            Ns::Num(n) => Value::Integer((*n).into()),
            Ns::Url(p) => {
                let u = if p.contains("://") { p.clone() } else { format!("file://{}", super::quote(p, "/")) };
                d.insert("NS.base".into(), Value::Uid(Uid::new(0)));
                d.insert("NS.relative".into(), self.field(&Ns::Str(u)));
                d.insert("$class".into(), self.class(&["NSURL", "NSObject"]));
                Value::Dictionary(d)
            }
            Ns::Uuid(u) => {
                let hex: String = u.chars().filter(|c| c.is_ascii_hexdigit()).collect();
                let bytes: Vec<u8> = (0..hex.len() / 2).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap_or(0)).collect();
                d.insert("NS.uuidbytes".into(), Value::Data(bytes));
                d.insert("$class".into(), self.class(&["NSUUID", "NSObject"]));
                Value::Dictionary(d)
            }
            Ns::Data(b) => {
                d.insert("NS.data".into(), Value::Data(b.clone()));
                d.insert("$class".into(), self.class(&["NSMutableData", "NSData", "NSObject"]));
                Value::Dictionary(d)
            }
            Ns::Array(xs) | Ns::MutArray(xs) | Ns::Set(xs) => {
                let items = xs.iter().map(|x| self.item(x)).collect();
                d.insert("NS.objects".into(), Value::Array(items));
                let chain: &[&str] = match v {
                    Ns::Array(_) => &["NSArray", "NSObject"],
                    Ns::MutArray(_) => &["NSMutableArray", "NSArray", "NSObject"],
                    _ => &["NSSet", "NSObject"],
                };
                d.insert("$class".into(), self.class(chain));
                Value::Dictionary(d)
            }
            Ns::Dict(kv) | Ns::MutDict(kv) => {
                let keys = kv.iter().map(|(k, _)| self.item(&Ns::Str(k.clone()))).collect();
                let vals = kv.iter().map(|(_, v)| self.item(v)).collect();
                d.insert("NS.keys".into(), Value::Array(keys));
                d.insert("NS.objects".into(), Value::Array(vals));
                let chain: &[&str] = if matches!(v, Ns::MutDict(_)) { &["NSMutableDictionary", "NSDictionary", "NSObject"] } else { &["NSDictionary", "NSObject"] };
                d.insert("$class".into(), self.class(chain));
                Value::Dictionary(d)
            }
            Ns::Obj(chain, fields) => {
                for (k, x) in fields {
                    let v = self.field(x);
                    d.insert((*k).into(), v);
                }
                d.insert("$class".into(), self.class(chain));
                Value::Dictionary(d)
            }
            _ => unreachable!("inline values are not objects"),
        };
        self.objs[k] = x;
        Value::Uid(Uid::new(k as u64))
    }
}

/// The archive's bytes (a binary plist)
pub fn archive(root: &Ns) -> Vec<u8> {
    let mut a = Archiver { objs: vec![Value::String("$null".into())], classes: vec![] };
    let top = a.field(root);
    let mut t = Dictionary::new();
    t.insert("root".into(), top);
    let mut d = Dictionary::new();
    d.insert("$archiver".into(), Value::String("NSKeyedArchiver".into()));
    d.insert("$objects".into(), Value::Array(a.objs));
    d.insert("$top".into(), Value::Dictionary(t));
    d.insert("$version".into(), Value::Integer(100000.into()));
    let mut out = vec![];
    let _ = Value::Dictionary(d).to_writer_binary(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objects_once_and_inline_numbers() {
        let b = archive(&Ns::Obj(&["X", "NSObject"], vec![("n", Ns::Int(3)), ("s", "a".into()), ("l", Ns::Array(vec![Ns::Int(1)])), ("none", Ns::Null)]));
        let v = Value::from_reader(std::io::Cursor::new(b)).unwrap();
        let objs = v.as_dictionary().unwrap()["$objects"].as_array().unwrap().clone();
        assert_eq!(objs[0].as_string(), Some("$null"));
        let root = objs[1].as_dictionary().unwrap();
        assert_eq!(root["n"].as_signed_integer(), Some(3));
        assert_eq!(root["none"], Value::Uid(Uid::new(0)));
        // (the array's member is an object of its own)
        assert!(objs.iter().any(|o| o.as_signed_integer() == Some(1)));
    }

    #[test]
    fn url_percent_encodes_spaces_and_special_chars() {
        let decode_rel = |raw: &str| -> String {
            let b = archive(&Ns::Url(raw.into()));
            let v = Value::from_reader(std::io::Cursor::new(b)).unwrap();
            let objs = v.as_dictionary().unwrap()["$objects"].as_array().unwrap();
            let url_obj = objs[1].as_dictionary().unwrap();
            let rel_uid = url_obj["NS.relative"].as_uid().unwrap().get() as usize;
            objs[rel_uid].as_string().unwrap().to_string()
        };
        assert_eq!(
            decode_rel("/Users/jane doe/My App #1/Foo?bar/café/Tests.xctest"),
            "file:///Users/jane%20doe/My%20App%20%231/Foo%3Fbar/caf%C3%A9/Tests.xctest"
        );
        assert_eq!(decode_rel("/tmp/plain_dir/Tests-1.0.xctest"), "file:///tmp/plain_dir/Tests-1.0.xctest");
        assert_eq!(decode_rel("https://example.com/a%20b?x=1#top"), "https://example.com/a%20b?x=1#top");
        assert_eq!(decode_rel("file:///already%20encoded/Tests.xctest"), "file:///already%20encoded/Tests.xctest");
    }
}
