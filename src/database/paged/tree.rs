//! High-key B+ tree. Each branch stores the exact maximum of every child.
//! Empty children are removed and single-child roots are collapsed. Sparse
//! non-root pages retain their level so every leaf stays at the same depth.
use super::*;
use std::collections::HashSet;
const MAX_DEPTH: usize = 64;
/// Find a cut where both halves fit on a page. Return `None` if no split is needed. The
/// closest balance is measured in encoded bytes because keys and values vary in size.
fn split<T: Item>(rows: &[(String, T)], size: usize) -> Result<Option<usize>> {
    let cap = size - OVERHEAD;
    let total = rows.iter().map(weight).sum::<usize>();
    if total <= cap {
        return Ok(None);
    }
    let mut prefix = 0;
    let mut best = None;
    for (i, row) in rows.iter().enumerate() {
        prefix += weight(row);
        if prefix <= cap && total - prefix <= cap {
            let candidate = (prefix.abs_diff(total - prefix), i + 1);
            best = Some(best.map_or(candidate, |b| candidate.min(b)));
        }
    }
    best.map(|(_, i)| Some(i))
        .ok_or(Error::InvalidConfig("page split cannot fit"))
}
/// Choose the first child whose maximum key can contain `key`. For maxima `"cat"` and
/// `"fox"`, `"dog"` goes right. A new largest key also belongs in the last child.
fn child(links: &Links, key: &str) -> usize {
    links
        .partition_point(|(k, _)| k.as_str() < key)
        .min(links.len() - 1)
}
impl Tree<'_> {
    fn store_cell(&mut self, v: Value) -> Result<Cell> {
        let (kind, mut bytes) = match v {
            Value::Text(s) => (0, s.into_bytes()),
            Value::Binary(b) => (1, b),
        };
        let len = bytes.len() as u32;
        let mut head = 0;
        if bytes.len() > self.m.inline() {
            // Build the chain from the end. Each new page can point to the next one because
            // that page already has an ID. Reading from head restores the original order.
            for chunk in bytes.chunks(self.m.chunk()).rev() {
                head = self.save(0, Node::Blob(head, chunk.to_vec()))?;
            }
            bytes = Vec::new();
        }
        Ok(Cell {
            kind,
            len,
            head,
            inline: bytes,
        })
    }
    /// Walk the overflow pages without joining their bytes. Reading, deleting and
    /// inspecting a large value all need the same chain and length checks.
    fn visit_blob(
        &mut self,
        cell: &Cell,
        mut visit: impl FnMut(&mut Self, u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        if cell.head == 0 {
            return Ok(());
        }
        let mut remaining = cell.len as usize;
        let mut id = cell.head;
        while remaining != 0 {
            let page = self.load(id)?;
            let Node::Blob(next, data) = page.as_ref() else {
                return Err(bad(self.m.offset(id)?, "expected overflow page"));
            };
            // A full chunk is required until the last page. Checking progress against the
            // declared length also bounds the walk if a link points back into the chain.
            if data.len() != remaining.min(self.m.chunk()) {
                return Err(bad(self.m.offset(id)?, "bad overflow length"));
            }
            visit(self, id, data)?;
            remaining -= data.len();
            id = *next;
        }
        if id != 0 {
            return Err(bad(0, "unterminated overflow chain"));
        }
        Ok(())
    }
    fn value(&mut self, cell: &Cell) -> Result<Value> {
        limit("value bytes", cell.len as u64, self.opts.max_value_bytes)?;
        let mut bytes = cell.inline.clone();
        self.visit_blob(cell, |_, _, data| {
            bytes.extend_from_slice(data);
            Ok(())
        })?;
        if cell.kind == 0 {
            Ok(Value::Text(
                String::from_utf8(bytes).map_err(|_| bad(0, "invalid text"))?,
            ))
        } else {
            Ok(Value::Binary(bytes))
        }
    }
    pub fn get(&mut self, key: &str) -> Result<Option<Value>> {
        let mut id = self.m.root;
        if id == 0 {
            return Ok(None);
        }
        for _ in 0..MAX_DEPTH {
            match self.load(id)?.as_ref() {
                Node::Leaf(rows) => {
                    // Keys in a leaf are sorted. Only decode a value after finding an exact
                    // match, since its bytes might occupy several more pages.
                    return match rows.binary_search_by(|x| x.0.as_str().cmp(key)) {
                        Ok(i) => self.value(&rows[i].1).map(Some),
                        Err(_) => Ok(None),
                    };
                }
                Node::Branch(links) => id = links[child(links, key)].1,
                _ => return Err(bad(self.m.offset(id)?, "expected tree node")),
            }
        }
        Err(bad(0, "excessive tree depth"))
    }
    /// Return the links that should replace one child in its parent. An empty page produces
    /// no link, an ordinary save produces one, and a split produces two.
    fn save_rows<T: Item>(
        &mut self,
        id: u64,
        mut rows: Vec<(String, T)>,
        node: impl Fn(Vec<(String, T)>) -> Node,
    ) -> Result<Links> {
        if rows.is_empty() {
            if id != 0 {
                self.retire(id)?
            }
            return Ok(Vec::new());
        }
        let right = split(&rows, self.m.size)?.map(|i| rows.split_off(i));
        let high = rows.last().unwrap().0.clone();
        let mut result = vec![(high, self.save(id, node(rows))?)];
        if let Some(rows) = right {
            let high = rows.last().unwrap().0.clone();
            result.push((high, self.save(0, node(rows))?));
        }
        Ok(result)
    }
    /// Follow a single search path down to a leaf. On the way back up, each parent records
    /// the replacement links, including any changed maximum key.
    fn change(
        &mut self,
        id: u64,
        key: String,
        value: Option<Value>,
        depth: usize,
    ) -> Result<Links> {
        if depth >= MAX_DEPTH {
            return Err(bad(0, "excessive tree depth"));
        }
        let page = if id == 0 {
            Arc::new(Node::Leaf(Vec::new()))
        } else {
            self.load(id)?
        };
        match page.as_ref() {
            Node::Leaf(existing) => {
                let mut rows = existing.clone();
                match rows.binary_search_by(|x| x.0.cmp(&key)) {
                    Ok(i) => {
                        // The old value may span extra pages. Record them for later reuse
                        // before dropping the only reference to the chain.
                        self.visit_blob(&rows[i].1, |t, id, _| t.retire(id))?;
                        if let Some(v) = value {
                            rows[i].1 = self.store_cell(v)?
                        } else {
                            rows.remove(i);
                            self.m.entries = self
                                .m
                                .entries
                                .checked_sub(1)
                                .ok_or(bad(0, "entry underflow"))?;
                        }
                    }
                    Err(i) => {
                        // A failed binary search gives the position where this key belongs.
                        // Inserting here keeps later searches and ordered scans correct.
                        if let Some(v) = value {
                            rows.insert(i, (key, self.store_cell(v)?));
                            self.m.entries = add(self.m.entries, 1)?;
                        } else {
                            return Ok(rows
                                .last()
                                .map(|x| (x.0.clone(), id))
                                .into_iter()
                                .collect());
                        }
                    }
                }
                self.save_rows(id, rows, Node::Leaf)
            }
            Node::Branch(existing) => {
                let i = child(existing, &key);
                let replacement = self.change(existing[i].1, key, value, depth + 1)?;
                let mut links = existing.clone();
                // One splice handles deletion, replacement and a split. Only this path
                // changes, so untouched siblings keep their existing page IDs.
                links.splice(i..=i, replacement);
                self.save_rows(id, links, Node::Branch)
            }
            _ => Err(bad(self.m.offset(id)?, "invalid tree node")),
        }
    }
    pub fn modify(&mut self, key: String, value: Option<Value>) -> Result<()> {
        limit("key bytes", key.len() as u64, self.m.max_key() as u64)?;
        if let Some(v) = &value {
            limit(
                "value bytes",
                v.byte_len() as u64,
                self.opts.max_value_bytes,
            )?
        }
        let links = self.change(self.m.root, key, value, 0)?;
        // An empty result clears the tree. Two links mean the old root split, so one new
        // branch becomes the parent of both halves.
        self.m.root = match links.len() {
            0 => 0,
            1 => links[0].1,
            _ => self.save(0, Node::Branch(links))?,
        };
        // A branch with one child adds a lookup without making a choice. Only collapse it
        // at the root so all leaves stay at the same depth.
        while self.m.root != 0 {
            let node = self.load(self.m.root)?;
            let Node::Branch(children) = node.as_ref() else {
                break;
            };
            if children.len() != 1 {
                break;
            }
            self.retire(self.m.root)?;
            self.m.root = children[0].1;
        }
        Ok(())
    }
    /// A false callback result stops traversal, including later subtrees.
    pub fn walk(
        &mut self,
        id: u64,
        start: &str,
        depth: usize,
        visitor: &mut impl FnMut(&str, Value) -> Result<bool>,
        matches: &impl Fn(&str) -> bool,
    ) -> Result<bool> {
        if depth >= MAX_DEPTH {
            return Err(bad(0, "excessive tree depth"));
        }
        if id == 0 {
            return Ok(true);
        }
        match self.load(id)?.as_ref() {
            Node::Leaf(rows) => {
                let pos = rows.partition_point(|r| r.0.as_str() < start);
                for (k, cell) in &rows[pos..] {
                    // Check the upper bound before fetching a potentially large value.
                    // Since the keys are sorted, the first nonmatch also ends the rest of
                    // the walk.
                    if !matches(k) || !visitor(k, self.value(cell)?)? {
                        return Ok(false);
                    }
                }
            }
            Node::Branch(links) => {
                // Skip entire subtrees whose maximum falls below the requested lower bound.
                let pos = links.partition_point(|r| r.0.as_str() < start);
                for (_, child) in &links[pos..] {
                    if !self.walk(*child, start, depth + 1, visitor, matches)? {
                        return Ok(false);
                    }
                }
            }
            _ => return Err(bad(self.m.offset(id)?, "invalid range node")),
        }
        Ok(true)
    }
    /// Account for every committed page exactly once. Pages can belong to the tree, a large
    /// value, the free list itself, or the pool of reusable space.
    pub fn verify(&mut self) -> Result<PageReport> {
        let mut report = PageReport {
            page_size: self.m.size,
            generation: self.m.generation,
            pages: self.m.pages,
            committed_bytes: self.m.bytes(),
            ..Default::default()
        };
        let mut seen = HashSet::new();
        if self.m.root != 0 {
            self.audit(self.m.root, None, 1, &mut seen, &mut report)?;
        }
        if report.entries != self.m.entries {
            return Err(bad(0, "incorrect row count"));
        }
        // Reuse the same set here. If a live page also appears on the free list, mark()
        // will reject it before a future writer can treat it as spare space.
        let mut id = self.m.free;
        while id != 0 {
            mark(&mut seen, id)?;
            let node = self.load(id)?;
            let Node::Free(next, ids) = node.as_ref() else {
                return Err(bad(0, "invalid free list"));
            };
            for &page in ids {
                mark(&mut seen, page)?;
            }
            report.free_pages += ids.len() as u64;
            report.free_list_pages += 1;
            id = *next;
        }
        if seen.len() as u64 != self.m.pages {
            return Err(bad(0, "unreachable pages"));
        }
        Ok(report)
    }
    /// Check one subtree and return its actual largest key so the parent can verify the
    /// boundary it uses to route searches.
    fn audit(
        &mut self,
        id: u64,
        lower: Option<&str>,
        depth: usize,
        seen: &mut HashSet<u64>,
        r: &mut PageReport,
    ) -> Result<String> {
        if depth > MAX_DEPTH {
            return Err(bad(0, "excessive tree depth"));
        }
        mark(seen, id)?;
        match self.load(id)?.as_ref() {
            Node::Leaf(rows) => {
                // The first leaf sets the expected depth. Every subsequent leaf must be
                // reachable in the same number of levels.
                if r.height != 0 && depth != r.height {
                    return Err(bad(0, "unbalanced tree"));
                }
                r.height = depth;
                r.leaves += 1;
                r.entries += rows.len() as u64;
                if lower.is_some_and(|x| x >= rows[0].0.as_str()) {
                    return Err(bad(0, "overlapping leaf keys"));
                }
                for (_, cell) in rows {
                    self.visit_blob(cell, |_, page, _| {
                        r.overflow_pages += 1;
                        mark(seen, page)
                    })?;
                    if cell.kind == 0 {
                        self.value(cell)?;
                    }
                }
                Ok(rows.last().unwrap().0.clone())
            }
            Node::Branch(links) => {
                r.branches += 1;
                let mut prev = lower;
                for (high, sub) in links {
                    if self.audit(*sub, prev, depth + 1, seen, r)? != *high {
                        return Err(bad(0, "wrong branch maximum"));
                    }
                    prev = Some(high.as_str());
                }
                Ok(links.last().unwrap().0.clone())
            }
            _ => Err(bad(0, "invalid child kind")),
        }
    }
}
fn mark(seen: &mut HashSet<u64>, id: u64) -> Result<()> {
    if !seen.insert(id) {
        return Err(bad(0, "shared or cyclic page"));
    }
    Ok(())
}
