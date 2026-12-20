//! The small part of XML that AWS uses: elements and text, no attributes that matter.
use quick_xml::{Reader, escape::escape, events::Event};

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Xml {
    pub name: String,
    pub value: String,
    pub children: Vec<Xml>,
}
impl Xml {
    pub fn new(name: &str) -> Xml {
        Xml { name: name.into(), ..Xml::default() }
    }
    pub fn leaf(name: &str, value: impl std::fmt::Display) -> Xml {
        Xml { name: name.into(), value: value.to_string(), children: vec![] }
    }
    pub fn with(mut self, children: impl IntoIterator<Item = Xml>) -> Xml {
        self.children.extend(children);
        self
    }
    pub fn get(&self, name: &str) -> Option<&Xml> {
        self.children.iter().find(|c| c.name == name)
    }
    /// Text of a child, or nothing.
    pub fn text(&self, name: &str) -> String {
        self.get(name).map_or_else(String::new, |x| x.value.clone())
    }
    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Xml> {
        self.children.iter().filter(move |c| c.name == name)
    }
    /// The first element with this name at any depth.
    pub fn find(&self, name: &str) -> Option<&Xml> {
        if self.name == name { Some(self) } else { self.children.iter().find_map(|c| c.find(name)) }
    }
    /// Elements of a list anywhere below, such as `DBInstances` and `DBInstance`.
    pub fn list(&self, list: &str, item: &str) -> Vec<&Xml> {
        self.find(list).map(|l| l.children.iter().filter(|c| c.name == item).collect()).unwrap_or_default()
    }
    pub fn write(&self) -> String {
        let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
        self.print(&mut out);
        out
    }
    fn print(&self, out: &mut String) {
        // A name may carry its name space: `ListBucketResult xmlns="…"`.
        let end = self.name.split(' ').next().unwrap_or_default();
        *out += &format!("<{}>{}", self.name, escape(&self.value));
        self.children.iter().for_each(|c| c.print(out));
        *out += &format!("</{end}>");
    }
}

pub fn parse(text: &str) -> Result<Xml, String> {
    let mut r = Reader::from_str(text);
    let mut open: Vec<Xml> = vec![Xml::default()];
    loop {
        match r.read_event().map_err(|e| e.to_string())? {
            Event::Start(s) => open.push(Xml::new(&String::from_utf8_lossy(s.local_name().as_ref()))),
            Event::Empty(s) => {
                let x = Xml::new(&String::from_utf8_lossy(s.local_name().as_ref()));
                open.last_mut().ok_or("it ends twice")?.children.push(x);
            }
            Event::End(_) => {
                let mut x = open.pop().ok_or("it ends twice")?;
                if !x.children.is_empty() {
                    x.value.clear(); // White space between elements.
                }
                open.last_mut().ok_or("it ends twice")?.children.push(x);
            }
            Event::Text(t) => {
                let t = t.decode().map_err(|e| e.to_string())?;
                open.last_mut().ok_or("text outside")?.value += &t;
            }
            Event::CData(t) => {
                open.last_mut().ok_or("text outside")?.value += &String::from_utf8_lossy(&t);
            }
            Event::GeneralRef(g) => {
                let c = match g.resolve_char_ref().map_err(|e| e.to_string())? {
                    Some(c) => c.to_string(),
                    None => match &g[..] {
                        b"amp" => "&".into(),
                        b"lt" => "<".into(),
                        b"gt" => ">".into(),
                        b"quot" => "\"".into(),
                        b"apos" => "'".into(),
                        _ => return Err("an entity is not known".into()),
                    },
                };
                open.last_mut().ok_or("text outside")?.value += &c;
            }
            Event::Eof => break,
            _ => {}
        }
    }
    // Cut off in the middle: never half an answer.
    let [top] = &mut open[..] else { return Err("it ends too early".into()) };
    if top.children.len() == 1 { Ok(top.children.remove(0)) } else { Err("it has no single root".into()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_what_it_writes_and_nothing_half() {
        let x = Xml::new("A").with([
            Xml::leaf("B", "a < b & \"c\" 'ü'"),
            Xml::new("L").with([Xml::leaf("m", 1), Xml::leaf("m", 2)]),
        ]);
        let t = x.write();
        assert_eq!(parse(&t).unwrap(), x);
        assert_eq!(x.list("L", "m").len(), 2);
        for end in 40..t.len() - 1 {
            if t.is_char_boundary(end) {
                assert!(parse(&t[..end]).is_err(), "{}", &t[..end]);
            }
        }
        assert_eq!(parse("<a xmlns='x'><b/>&#65;\n </a>").unwrap().children[0].name, "b");
    }
}
