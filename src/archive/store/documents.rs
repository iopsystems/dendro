//! Archive-level documents (FORMAT.md §3.6) on v6: each revision is a
//! `PutDocument` operation, and a revision's id is its ordinal among them
//! (FORMAT-v6.md §3.2).

use super::super::types::*;
use super::super::v6::catalog::{Catalog, Document as Rev};
use super::super::v6::ops::{Op, PutDocument};
use super::mutate::Transaction;
use super::{mint_uuid, wall_now_ms_ns, Archive, ArchiveMut};
use crate::error::{Error, Result};
use std::collections::BTreeMap;

/// A document's `(kind, name)`.
type DocKey = (String, String);

/// For a document a copy inserted into: the newest revision before the
/// copy's first insert (uuid, and whether it is a deletion), and the uuid of
/// the last revision the copy inserted.
type Touched = (Option<(String, bool)>, String);

fn check_key(kind: &str, name: &str) -> Result<()> {
    if kind.is_empty() || name.is_empty() {
        return Err(Error::Message(format!(
            "a document needs a kind and a name; got kind {kind:?}, name {name:?}"
        )));
    }
    if kind.starts_with(RESERVED_KIND_PREFIX) {
        return Err(Error::Message(format!(
            "document kind {kind:?} is reserved: kinds starting {RESERVED_KIND_PREFIX:?} are \
             dendro's"
        )));
    }
    Ok(())
}

/// Whether `body` is JSON (RFC 8259), without building it. `IgnoredAny`
/// keeps nothing and has no nesting limit.
fn check_json(kind: &str, name: &str, body: &str) -> Result<()> {
    serde_json::from_str::<serde_core::de::IgnoredAny>(body)
        .map(|_| ())
        .map_err(|e| Error::Message(format!("document {kind}/{name}: the body is not JSON: {e}")))
}

/// The id of the revision whose uuid is `uuid`.
fn id_of(c: &Catalog, uuid: &str) -> Option<i64> {
    c.documents
        .iter()
        .position(|d| d.uuid == uuid)
        .map(|i| i as i64 + 1)
}

/// The newest revision of `(kind, name)`, with its id.
fn newest<'a>(c: &'a Catalog, kind: &str, name: &str) -> Option<(i64, &'a Rev)> {
    c.documents
        .iter()
        .enumerate()
        .rev()
        .find(|(_, d)| d.kind == kind && d.name == name)
        .map(|(i, d)| (i as i64 + 1, d))
}

impl Archive {
    /// A revision as the API returns it, its body read and checked.
    fn revision(&self, id: i64, rev: &Rev) -> Result<Revision> {
        let supersedes = match &rev.supersedes {
            Some(u) => self.with(|c| id_of(c, u))?,
            None => None,
        };
        Ok(match &rev.content {
            None => Revision::Delete(Deletion {
                id,
                uuid: rev.uuid.clone(),
                kind: rev.kind.clone(),
                name: rev.name.clone(),
                created_wall_ns: rev.created_wall_ns,
                supersedes,
            }),
            Some((schema, _)) => {
                let index = usize::try_from(id - 1).expect("an id is positive");
                let body = self
                    .fetch(|c| {
                        c.documents
                            .get(index)
                            .and_then(|d| d.content.as_ref().map(|x| x.1))
                    })?
                    .ok_or_else(|| Error::Evicted {
                        what: self.what.clone(),
                    })?;
                let body = String::from_utf8(body).map_err(|_| {
                    super::corrupt(
                        &self.what,
                        format!("document revision {id} has a body that is not UTF-8"),
                    )
                })?;
                Revision::Put(Document {
                    id,
                    uuid: rev.uuid.clone(),
                    kind: rev.kind.clone(),
                    name: rev.name.clone(),
                    schema: schema.clone(),
                    body,
                    created_wall_ns: rev.created_wall_ns,
                    supersedes,
                })
            }
        })
    }

    /// The current document `(kind, name)`: its newest revision, or `None`
    /// when it has none or the newest is a deletion. "Newest" is by id,
    /// which is the order revisions were written in this file.
    pub fn document(&self, kind: &str, name: &str) -> Result<Option<Document>> {
        self.one_view(|| {
            let Some((id, rev)) =
                self.with(|c| newest(c, kind, name).map(|(i, d)| (i, d.clone())))?
            else {
                return Ok(None);
            };
            Ok(match self.revision(id, &rev)? {
                Revision::Put(d) => Some(d),
                Revision::Delete(_) => None,
            })
        })
    }

    /// Every current document of `kind`, by name. Deleted documents are
    /// left out; [`document_history`](Self::document_history) has them.
    pub fn documents(&self, kind: &str) -> Result<Vec<Document>> {
        self.one_view(|| {
            let current: Vec<(i64, Rev)> = self.with(|c| {
                let mut by_name: std::collections::BTreeMap<&str, (i64, &Rev)> = Default::default();
                for (i, d) in c.documents.iter().enumerate() {
                    if d.kind == kind {
                        by_name.insert(&d.name, (i as i64 + 1, d));
                    }
                }
                by_name
                    .into_values()
                    .filter(|(_, d)| d.content.is_some())
                    .map(|(i, d)| (i, d.clone()))
                    .collect()
            })?;
            let mut out = Vec::with_capacity(current.len());
            for (id, rev) in current {
                if let Revision::Put(d) = self.revision(id, &rev)? {
                    out.push(d);
                }
            }
            Ok(out)
        })
    }

    /// Every kind with at least one current document, alphabetically.
    pub fn document_kinds(&self) -> Result<Vec<String>> {
        self.with(|c| {
            let mut newest: std::collections::BTreeMap<(&str, &str), bool> = Default::default();
            for d in &c.documents {
                newest.insert((&d.kind, &d.name), d.content.is_some());
            }
            let mut kinds: Vec<String> = newest
                .into_iter()
                .filter(|(_, live)| *live)
                .map(|((k, _), _)| k.to_string())
                .collect();
            kinds.dedup();
            kinds
        })
    }

    /// Every revision of `(kind, name)`, oldest first, deletions included.
    /// The last is current unless it is a [`Revision::Delete`].
    pub fn document_history(&self, kind: &str, name: &str) -> Result<Vec<Revision>> {
        self.one_view(|| {
            let revs: Vec<(i64, Rev)> = self.with(|c| {
                c.documents
                    .iter()
                    .enumerate()
                    .filter(|(_, d)| d.kind == kind && d.name == name)
                    .map(|(i, d)| (i as i64 + 1, d.clone()))
                    .collect()
            })?;
            revs.iter().map(|(id, r)| self.revision(*id, r)).collect()
        })
    }

    /// Every revision of every document, in id order, for the
    /// copy-forward's comparison (FORMAT-v6.md §14.3).
    #[cfg(feature = "read-v5")]
    pub(crate) fn document_revisions(&self) -> Result<Vec<Revision>> {
        self.one_view(|| {
            let revs: Vec<(i64, Rev)> = self.with(|c| {
                c.documents
                    .iter()
                    .enumerate()
                    .map(|(i, d)| (i as i64 + 1, d.clone()))
                    .collect()
            })?;
            revs.iter().map(|(id, r)| self.revision(*id, r)).collect()
        })
    }
}

impl ArchiveMut {
    /// Write a new revision of document `(kind, name)` and return its id and
    /// uuid.
    ///
    /// The revision supersedes whatever was current, and becomes current
    /// itself; the earlier revisions stay in
    /// [`document_history`](Archive::document_history). Nothing is
    /// overwritten. `schema` names the body's type and version (say
    /// `"myapp.view/1"`) and is stored without being read. `body` must be
    /// JSON (RFC 8259, with no nesting limit), and is refused otherwise; it
    /// is stored as given.
    ///
    /// `kind` and `name` must be non-empty, and a `kind` starting with
    /// [`RESERVED_KIND_PREFIX`] is refused.
    ///
    /// For an archive a [`Writer`](crate::writer::Writer) is recording, which
    /// an `ArchiveMut` cannot open, use
    /// [`Writer::put_document`](crate::writer::Writer::put_document).
    pub fn put_document(
        &mut self,
        kind: &str,
        name: &str,
        schema: &str,
        body: &str,
    ) -> Result<RevisionId> {
        self.transaction(|tx| tx.put_document(kind, name, schema, body))
    }

    /// [`put_document`](Self::put_document), refused with
    /// [`Error::DocumentConflict`] unless the current document is the
    /// revision whose [`uuid`](Document::uuid) is `expected` (`None`: unless
    /// there is no current document).
    pub fn put_document_if_current(
        &mut self,
        kind: &str,
        name: &str,
        schema: &str,
        body: &str,
        expected: Option<&str>,
    ) -> Result<RevisionId> {
        self.transaction(|tx| tx.put_document_if_current(kind, name, schema, body, expected))
    }

    /// Delete document `(kind, name)` by writing a deletion revision, and
    /// return its id and uuid. The history is kept. `None`, and nothing
    /// written, when there is no current document to delete.
    pub fn delete_document(&mut self, kind: &str, name: &str) -> Result<Option<RevisionId>> {
        self.transaction(|tx| tx.delete_document(kind, name))
    }
}

impl Transaction<'_> {
    fn put(
        &self,
        kind: &str,
        name: &str,
        schema: &str,
        body: &str,
        expected: Option<Option<&str>>,
    ) -> Result<RevisionId> {
        check_key(kind, name)?;
        if schema.is_empty() {
            return Err(Error::Message(format!(
                "document {kind}/{name} needs a schema naming its body's type"
            )));
        }
        check_json(kind, name, body)?;
        let (head, id) = {
            let c = self.staged();
            let head = newest(&c, kind, name).map(|(_, d)| (d.uuid.clone(), d.content.is_some()));
            (head, c.documents.len() as i64 + 1)
        };
        if let Some(expected) = expected {
            let current = head.as_ref().filter(|h| h.1).map(|h| h.0.as_str());
            if current != expected {
                return Err(Error::DocumentConflict {
                    kind: kind.to_string(),
                    name: name.to_string(),
                    expected: expected.map(str::to_string),
                    current: current.map(str::to_string),
                });
            }
        }
        let uuid = mint_uuid()?;
        self.push(Op::PutDocument(PutDocument {
            uuid: uuid.clone(),
            kind: kind.to_string(),
            name: name.to_string(),
            content: Some((schema.to_string(), body.as_bytes().to_vec())),
            created_wall_ns: wall_now_ms_ns(),
            supersedes: head.map(|h| h.0),
        }))?;
        Ok(RevisionId { id, uuid })
    }

    /// [`ArchiveMut::put_document`] as part of this commit.
    pub fn put_document(
        &self,
        kind: &str,
        name: &str,
        schema: &str,
        body: &str,
    ) -> Result<RevisionId> {
        self.put(kind, name, schema, body, None)
    }

    /// [`ArchiveMut::put_document_if_current`] as part of this commit.
    pub fn put_document_if_current(
        &self,
        kind: &str,
        name: &str,
        schema: &str,
        body: &str,
        expected: Option<&str>,
    ) -> Result<RevisionId> {
        self.put(kind, name, schema, body, Some(expected))
    }

    /// [`ArchiveMut::delete_document`] as part of this commit.
    pub fn delete_document(&self, kind: &str, name: &str) -> Result<Option<RevisionId>> {
        check_key(kind, name)?;
        let (head, id) = {
            let c = self.staged();
            let head = newest(&c, kind, name)
                .filter(|(_, d)| d.content.is_some())
                .map(|(_, d)| d.uuid.clone());
            (head, c.documents.len() as i64 + 1)
        };
        let Some(current) = head else {
            return Ok(None);
        };
        let uuid = mint_uuid()?;
        self.push(Op::PutDocument(PutDocument {
            uuid: uuid.clone(),
            kind: kind.to_string(),
            name: name.to_string(),
            content: None,
            created_wall_ns: wall_now_ms_ns(),
            supersedes: Some(current),
        }))?;
        Ok(Some(RevisionId { id, uuid }))
    }

    /// The body of revision `uuid` as this commit leaves it: from an
    /// operation the commit has staged, or else from the file.
    fn held_body(&self, uuid: &str) -> Result<Option<Vec<u8>>> {
        for op in self.ops().iter().rev() {
            if let Op::PutDocument(p) = op {
                if p.uuid == uuid {
                    return Ok(p.content.as_ref().map(|c| c.1.clone()));
                }
            }
        }
        let db = self.db();
        let Some(index) = db.with(|c| c.documents.iter().position(|d| d.uuid == uuid))? else {
            return Ok(None);
        };
        db.fetch(|c| {
            c.documents
                .get(index)
                .and_then(|d| d.content.as_ref().map(|x| x.1))
        })
    }

    /// Every document revision `src` holds, oldest first, into this commit,
    /// skipping any whose uuid the archive already has, which must then
    /// match it. See [`copy_documents_into`](crate::rewrite::copy_documents_into).
    #[cfg_attr(not(feature = "write"), allow(dead_code))]
    pub(crate) fn copy_documents_from(&self, src: &Archive) -> Result<CopiedDocuments> {
        self.atomic(|| {
            src.read_snapshot(|src| {
                let revs: Vec<Rev> = src.with(|c| c.documents.clone())?;
                let mut report = CopiedDocuments::default();
                // Revisions at this index and above are ones this copy wrote.
                let first_new = self.staged().documents.len();
                // Per document this copy inserted into: the newest revision
                // before the first insert (uuid, and whether it is a deletion),
                // and the uuid of the last revision inserted.
                let mut touched: BTreeMap<DocKey, Touched> = BTreeMap::new();
                for (i, rev) in revs.iter().enumerate() {
                    let content = match &rev.content {
                        None => None,
                        Some((schema, _)) => {
                            let body = src
                                .fetch(|c| {
                                    c.documents
                                        .get(i)
                                        .and_then(|d| d.content.as_ref().map(|x| x.1))
                                })?
                                .ok_or_else(|| Error::Evicted {
                                    what: src.what.clone(),
                                })?;
                            Some((schema.clone(), body))
                        }
                    };
                    let held = self
                        .staged()
                        .documents
                        .iter()
                        .find(|d| d.uuid == rev.uuid)
                        .map(|d| {
                            (
                                d.kind.clone(),
                                d.name.clone(),
                                d.content.as_ref().map(|c| c.0.clone()),
                            )
                        });
                    if let Some((kind, name, schema)) = held {
                        let same = kind == rev.kind
                            && name == rev.name
                            && schema.as_ref() == content.as_ref().map(|c| &c.0)
                            && self.held_body(&rev.uuid)?.as_ref()
                                == content.as_ref().map(|c| &c.1);
                        if !same {
                            return Err(Error::Message(format!(
                                "document revision {} ({}/{}) is in both archives with different \
                             contents; a revision never changes, so one of the two files is \
                             wrong, and the copy cannot tell which",
                                rev.uuid, rev.kind, rev.name
                            )));
                        }
                        continue;
                    }
                    // A pointer this archive cannot resolve (the source's
                    // catalog holds every revision a revision supersedes, but a
                    // file this crate did not write may not) is carried as
                    // superseding nothing rather than failing the copy.
                    let supersedes = rev.supersedes.clone().filter(|u| {
                        let known = self.staged().documents.iter().any(|d| &d.uuid == u);
                        if !known {
                            tracing::warn!(
                            "document {}/{}: revision {} supersedes {u}, which neither archive \
                             holds; copied as superseding nothing",
                            rev.kind,
                            rev.name,
                            rev.uuid
                        );
                        }
                        known
                    });
                    let key = (rev.kind.clone(), rev.name.clone());
                    // The newest revision before this copy touched the document,
                    // captured once: later inserts of this copy must not become
                    // the baseline.
                    let before = match touched.remove(&key) {
                        Some((before, _)) => before,
                        None => newest(&self.staged(), &rev.kind, &rev.name)
                            .map(|(_, d)| (d.uuid.clone(), d.content.is_none())),
                    };
                    self.push(Op::PutDocument(PutDocument {
                        uuid: rev.uuid.clone(),
                        kind: rev.kind.clone(),
                        name: rev.name.clone(),
                        content,
                        created_wall_ns: rev.created_wall_ns,
                        supersedes,
                    }))?;
                    touched.insert(key, (before, rev.uuid.clone()));
                    report.inserted += 1;
                }
                let staged = self.staged();
                for ((kind, name), (before, last)) in touched {
                    if let Some((before_uuid, before_deleted)) = before {
                        let (reaches, shares) = ancestry(&staged, &last, &before_uuid, first_new);
                        // A deletion with nothing in common with the incoming
                        // chain was a document that no longer existed; anything
                        // else the new revision does not supersede was displaced.
                        if !reaches && (!before_deleted || shares) {
                            let current = newest(&staged, &kind, &name)
                                .map(|(_, d)| d.uuid.clone())
                                .unwrap_or_default();
                            report.forked.push(Fork {
                                kind: kind.clone(),
                                name: name.clone(),
                                displaced: before_uuid,
                                current,
                            });
                        }
                    }
                    report.current.push((kind, name));
                }
                Ok(report)
            })
        })
    }
}

/// Follow `supersedes` back from revision `uuid`: whether the chain reaches
/// `target`, and whether it passes through a revision at an index below
/// `first_new`, one the archive held before the copy.
fn ancestry(c: &Catalog, uuid: &str, target: &str, first_new: usize) -> (bool, bool) {
    let mut at = Some(uuid.to_string());
    let mut seen = std::collections::BTreeSet::new();
    let mut shares = false;
    while let Some(u) = at {
        if u == target {
            return (true, shares);
        }
        if !seen.insert(u.clone()) {
            break;
        }
        let Some(i) = c.documents.iter().position(|d| d.uuid == u) else {
            break;
        };
        shares |= i < first_new;
        at = c.documents[i].supersedes.clone();
    }
    (false, shares)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A copy meeting a revision the destination holds under the same uuid
    /// with any field different is refused, and writes nothing. The
    /// destination's revision is written with the operation directly, as
    /// no public call chooses a revision's uuid.
    #[test]
    fn a_revision_held_with_different_contents_refuses_the_copy() {
        let mut src = ArchiveMut::create_in_memory().unwrap();
        let rev = src.put_document("k", "main", "s/1", "1").unwrap();
        let src = Archive::open_bytes(src.serialize().unwrap()).unwrap();
        let same = PutDocument {
            uuid: rev.uuid.clone(),
            kind: "k".into(),
            name: "main".into(),
            content: Some(("s/1".into(), b"1".to_vec())),
            created_wall_ns: 0,
            supersedes: None,
        };
        let mut kind = same.clone();
        kind.kind = "other".into();
        let mut name = same.clone();
        name.name = "other".into();
        let mut schema = same.clone();
        schema.content = Some(("s/2".into(), b"1".to_vec()));
        let mut body = same.clone();
        body.content = Some(("s/1".into(), b"2".to_vec()));
        let mut deleted = same.clone();
        deleted.content = None;
        for (field, held) in [
            ("kind", kind),
            ("name", name),
            ("schema", schema),
            ("body", body),
            ("content", deleted),
        ] {
            let mut dst = ArchiveMut::create_in_memory().unwrap();
            dst.transaction(|tx| tx.push(Op::PutDocument(held.clone())))
                .unwrap();
            let commits = dst.commits();
            let got = dst.transaction(|tx| tx.copy_documents_from(&src));
            assert!(
                matches!(&got, Err(Error::Message(m)) if m.contains("different contents")),
                "{field}: {got:?}"
            );
            assert_eq!(dst.commits(), commits, "{field}: the refused copy wrote");
        }
        // The control: the same revision held is skipped, not refused.
        let mut dst = ArchiveMut::create_in_memory().unwrap();
        dst.transaction(|tx| tx.push(Op::PutDocument(same.clone())))
            .unwrap();
        let copied = dst.transaction(|tx| tx.copy_documents_from(&src)).unwrap();
        assert_eq!(copied.inserted, 0);
    }
}
