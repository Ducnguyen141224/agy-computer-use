//! A single bounded baseline per managed tab. Never persist page data on disk.
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct Sample {
    pub id: String,
    pub text: String,
    pub clipped: bool,
    pub signal: u64,
    pub tail: bool,
    pub limit: usize,
    pub url: String,
}

impl Sample {
    pub fn new(
        text: String,
        clipped: bool,
        signal: u64,
        tail: bool,
        limit: usize,
        url: String,
    ) -> Self {
        Self {
            id: Uuid::new_v4().simple().to_string(),
            text,
            clipped,
            signal,
            tail,
            limit,
            url,
        }
    }

    // The page's inexpensive comparison signal is only a wake-up hint.
    // Decide equality and the exact patch here using the actual bounded strings.
    pub fn reply(&mut self, previous: Option<&Sample>) -> Value {
        let Some(old) = previous else {
            return json!({"kind":"full","text":self.text});
        };
        if old.text == self.text && old.clipped == self.clipped {
            self.id.clone_from(&old.id);
            return json!({"kind":"unchanged"});
        }
        let a: Vec<_> = old.text.lines().collect();
        let b: Vec<_> = self.text.lines().collect();
        let start = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
        let end = a[start..]
            .iter()
            .rev()
            .zip(b[start..].iter().rev())
            .take_while(|(x, y)| x == y)
            .count();
        let patch = json!({"kind":"delta","at":start,"remove":a.len()-start-end,"lines":&b[start..b.len()-end]});
        let full = json!({"kind":"full","text":self.text});
        if patch.to_string().len() < full.to_string().len() {
            patch
        } else {
            full
        }
    }
}

// No user code or cached page text is injected. Coalesce rapid mutations and
// read one final sample at the deadline even in a throttled/background tab.
pub(crate) const READ: &str = r#"function(args) {
  const sample = () => {
    const raw = document.body?.innerText ?? '';
    const clipped = raw.length > args.limit;
    let text = clipped ? (args.tail ? raw.slice(-args.limit) : raw.slice(0,args.limit)) : raw;
    if (clipped) text = text.replace(/^[\uDC00-\uDFFF]|[\uD800-\uDBFF]$/g, '');
    text = text.split(/\r?\n/).map(s => s.trim()).filter(Boolean).join('\n');
    let signal = clipped ? 1 : 0;
    for (let i=0; i<text.length; i++) signal = (Math.imul(signal,31) + text.charCodeAt(i)) >>> 0;
    return {text, clipped, signal};
  };
  const initial = sample();
  if (!args.wait || initial.signal !== args.signal) return initial;
  return new Promise((resolve,reject) => {
    let timer, queued;
    const finish = (v,err) => {
      observer.disconnect();
      clearTimeout(timer);
      clearTimeout(queued);
      if (err) reject(err); else resolve(v);
    };
    const check = final => {
      queued = undefined;
      try {
        const v = sample();
        if (final || v.signal !== args.signal) finish(v);
      } catch(e) { finish(null,e); }
    };
    const observer = new MutationObserver(() => {
      if (queued === undefined) queued = setTimeout(() => check(false),16);
    });
    observer.observe(document, {subtree:true, childList:true, characterData:true, attributes:true,
      attributeFilter:['hidden','open','class','style','aria-hidden']});
    timer = setTimeout(() => check(true), args.wait);
  });
}"#;

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(s: &str) -> Sample {
        Sample::new(s.to_owned(), false, 7, false, 1800, "test".into())
    }
    #[test]
    fn deltas_preserve_repeated_lines_unicode_and_deletions() {
        let prefix = "dòng trùng\n".repeat(20);
        let old = sample(&format!("{prefix}A\nB\nD"));
        for (tail, remove, lines) in [
            ("A\n🌱\nD", 1, json!(["🌱"])),
            ("A\nD", 1, json!([])),
            ("A\nC\nB\nD", 0, json!(["C"])),
        ] {
            let patch = sample(&format!("{prefix}{tail}")).reply(Some(&old));
            assert_eq!(
                patch,
                json!({"kind":"delta","at":21,"remove":remove,"lines":lines})
            );
        }
        let mut same = old.clone();
        assert_eq!(same.reply(Some(&old))["kind"], "unchanged");
        assert_eq!(same.id, old.id);
        assert_eq!(sample("khác").reply(Some(&old))["kind"], "full");
        assert_eq!(sample("").reply(None)["text"], "");
    }
}
