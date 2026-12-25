//! Document Security Store (`/DSS`) and Validation-Related Information (`/VRI`) for `PAdES`
//! long-term validation (ISO 32000-2, 12.8.4.3; ETSI EN 319 142-1).

use std::collections::{BTreeMap, HashSet};

use rupdf_codec::crypto::{sha1, sha256};
use rupdf_codec::encode_flate;

use super::certificate::Certificate;
use super::revocation::{self, Evidence};
use super::signer::{ValidationRequest, ValidationSource};
use crate::protect::ProtectError;
use crate::protect::read;
use crate::syntax::{Dict, Edit, File, ObjRef, Object, PdfDate, Stream};

/// Compression level for new DSS certificate, CRL, and OCSP streams.
const FLATE_LEVEL: u8 = 6;

/// Maximum certificates followed when collecting issuer chains from AIA URLs.
const MAX_COLLECT_CHAIN: usize = 12;

/// Validation material associated with one signature in `/DSS /VRI`.
#[derive(Debug, Clone, Default)]
pub(super) struct VriEntry {
    pub(super) certificates: Vec<Certificate>,
    pub(super) crls: Vec<Vec<u8>>,
    pub(super) ocsps: Vec<Vec<u8>>,
    pub(super) timestamp: Option<Vec<u8>>,
    pub(super) updated: Option<PdfDate>,
}

/// Validation material stored in a document's `/DSS` dictionary.
#[derive(Debug, Clone, Default)]
pub(super) struct DssData {
    pub(super) certificates: Vec<Certificate>,
    pub(super) crls: Vec<Vec<u8>>,
    pub(super) ocsps: Vec<Vec<u8>>,
    pub(super) vri: BTreeMap<String, VriEntry>,
}

impl DssData {
    /// Collects all certificates in the document security store and VRI entries.
    pub(super) fn all_certificates(&self) -> Vec<Certificate> {
        let mut out = self.certificates.clone();
        for entry in self.vri.values() {
            for cert in &entry.certificates {
                if !out.contains(cert) {
                    out.push(cert.clone());
                }
            }
        }
        out
    }

    /// Combines all CRLs and OCSP responses in DSS (plus the matching VRI entry, if any) into an
    /// [`Evidence`] set.
    pub(super) fn evidence_for(&self, vri_hash: Option<&str>) -> Evidence {
        let mut lists = self.crls.clone();
        let mut responses = self.ocsps.clone();
        if let Some(key) = vri_hash
            && let Some(entry) = self.vri.get(key)
        {
            for list in &entry.crls {
                if !lists.contains(list) {
                    lists.push(list.clone());
                }
            }
            for response in &entry.ocsps {
                if !responses.contains(response) {
                    responses.push(response.clone());
                }
            }
        } else {
            for entry in self.vri.values() {
                for list in &entry.crls {
                    if !lists.contains(list) {
                        lists.push(list.clone());
                    }
                }
                for response in &entry.ocsps {
                    if !responses.contains(response) {
                        responses.push(response.clone());
                    }
                }
            }
        }
        Evidence { lists, responses }
    }
}

/// Computes the `/VRI` dictionary key for a signature's raw DER `/Contents` bytes:
/// uppercase hexadecimal SHA-1 digest (ISO 32000-2, 12.8.4.3.2).
#[must_use]
pub(super) fn vri_key(signature_der: &[u8]) -> String {
    let digest = sha1(signature_der);
    let mut out = String::with_capacity(40);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02X}");
    }
    out
}

/// Reads `/DSS` from the catalog of `file`.
#[must_use]
pub(super) fn read_dss(file: &File) -> DssData {
    let dss = file.get(&file.root(), "DSS");
    let Some(dict) = dss.as_dict() else {
        return DssData::default();
    };
    let mut data = DssData {
        certificates: read_cert_streams(file, dict, "Certs"),
        crls: read_raw_streams(file, dict, "CRLs"),
        ocsps: read_raw_streams(file, dict, "OCSPs"),
        vri: BTreeMap::new(),
    };
    if let Object::Dict(vri_dict) = file.get(dict, "VRI") {
        for (key, value) in vri_dict.iter() {
            let resolved = file.resolve(value);
            let Some(entry_dict) = resolved.as_dict() else {
                continue;
            };
            let timestamp = match file.get(entry_dict, "TS") {
                Object::Stream(stream) => Some(file.stream_bytes(&stream).data),
                _ => None,
            };
            let updated = read::text(file, entry_dict, "TU").and_then(|t| PdfDate::parse(&t));
            data.vri.insert(
                key.to_text().into_owned(),
                VriEntry {
                    certificates: read_cert_streams(file, entry_dict, "Cert"),
                    crls: read_raw_streams(file, entry_dict, "CRL"),
                    ocsps: read_raw_streams(file, entry_dict, "OCSP"),
                    timestamp,
                    updated,
                },
            );
        }
    }
    data
}

/// Fetches missing issuer certificates, OCSP responses, and CRLs for `chain` via `source`.
pub(super) fn collect_validation(
    initial_chain: &[Certificate],
    extra_certificates: &[Certificate],
    source: &dyn ValidationSource,
) -> VriEntry {
    let mut certs = Vec::new();
    let mut crls = Vec::new();
    let mut ocsps = Vec::new();

    for cert in initial_chain.iter().chain(extra_certificates) {
        if !certs.contains(cert) {
            certs.push(cert.clone());
        }
    }

    // Walk issuer links, fetching AIA issuer certificates when missing.
    let mut cursor = 0;
    while cursor < certs.len() && certs.len() < MAX_COLLECT_CHAIN {
        let current = certs[cursor].clone();
        cursor += 1;
        if current.is_self_issued() {
            continue;
        }
        let has_issuer = certs
            .iter()
            .any(|candidate| candidate != &current && current.names_issuer(candidate));
        if !has_issuer {
            for url in current.issuer_locations() {
                let req = ValidationRequest::IssuerCertificate { url: url.clone() };
                if let Ok(bytes) = source.fetch(&req)
                    && let Ok(issuer) = Certificate::from_bytes(&bytes)
                    && !certs.contains(&issuer)
                {
                    certs.push(issuer);
                    break;
                }
            }
        }
    }

    // For every non-root certificate with a known issuer, request OCSP and/or CRL.
    for cert in &certs {
        if cert.is_self_issued() {
            continue;
        }
        let issuer = certs
            .iter()
            .find(|candidate| *candidate != cert && cert.names_issuer(candidate));
        let mut got_ocsp = false;
        if let Some(issuer) = issuer
            && let Some(request) = revocation::ocsp_request(cert, issuer)
        {
            for url in cert.ocsp_locations() {
                let req = ValidationRequest::Ocsp {
                    url: url.clone(),
                    request: request.clone(),
                };
                if let Ok(response) = source.fetch(&req)
                    && !response.is_empty()
                {
                    if !ocsps.contains(&response) {
                        ocsps.push(response);
                    }
                    got_ocsp = true;
                    break;
                }
            }
        }
        if !got_ocsp {
            for url in cert.revocation_list_locations() {
                let req = ValidationRequest::RevocationList { url: url.clone() };
                if let Ok(crl) = source.fetch(&req)
                    && revocation::is_revocation_list(&crl)
                    && !crls.contains(&crl)
                {
                    crls.push(crl);
                    break;
                }
            }
        }
    }

    // Collect any OCSP responder certificates embedded in fetched OCSP responses.
    let responder_certs: Vec<Certificate> = ocsps
        .iter()
        .flat_map(|resp| revocation::response_certificates(resp))
        .collect();
    for cert in responder_certs {
        if !certs.contains(&cert) {
            certs.push(cert);
        }
    }

    VriEntry {
        certificates: certs,
        crls,
        ocsps,
        timestamp: None,
        updated: None,
    }
}

/// Merges `vri_entries` (keyed by VRI SHA-1 hex string) into `/DSS` in `edit`.
///
/// Reuses existing stream objects when identical bytes are already stored in `/DSS`.
pub(super) fn merge_dss(
    edit: &mut Edit,
    vri_entries: &[(String, VriEntry)],
    now: Option<PdfDate>,
) -> Result<(), ProtectError> {
    let file = edit.file().clone();
    let root = file.root();
    let existing_dss_ref = root.get("DSS").and_then(Object::as_reference);
    let mut dss_dict = read::dict(&file, &root, "DSS");
    dss_dict.set("Type", Object::name("DSS"));

    let mut cert_pool = StreamPool::from_array(&file, &dss_dict, "Certs");
    let mut crl_pool = StreamPool::from_array(&file, &dss_dict, "CRLs");
    let mut ocsp_pool = StreamPool::from_array(&file, &dss_dict, "OCSPs");

    let mut vri_dict = read::dict(&file, &dss_dict, "VRI");

    for (key, entry) in vri_entries {
        let mut entry_cert_refs = Vec::new();
        for cert in &entry.certificates {
            let id = cert_pool.intern(edit, cert.der());
            entry_cert_refs.push(Object::Reference(id));
        }
        let mut entry_crl_refs = Vec::new();
        for crl in &entry.crls {
            let id = crl_pool.intern(edit, crl);
            entry_crl_refs.push(Object::Reference(id));
        }
        let mut entry_ocsp_refs = Vec::new();
        for ocsp in &entry.ocsps {
            let id = ocsp_pool.intern(edit, ocsp);
            entry_ocsp_refs.push(Object::Reference(id));
        }

        let mut vri_entry = Dict::new();
        if !entry_cert_refs.is_empty() {
            vri_entry.set("Cert", entry_cert_refs);
        }
        if !entry_crl_refs.is_empty() {
            vri_entry.set("CRL", entry_crl_refs);
        }
        if !entry_ocsp_refs.is_empty() {
            vri_entry.set("OCSP", entry_ocsp_refs);
        }
        if let Some(ts) = &entry.timestamp {
            let ts_ref = add_packed_stream(edit, ts);
            vri_entry.set("TS", ts_ref);
        }
        if let Some(date) = entry.updated.or(now) {
            vri_entry.set("TU", date.to_pdf_string());
        }
        let vri_ref = edit.add(vri_entry);
        vri_dict.set(key.as_str(), vri_ref);
    }

    if !cert_pool.refs.is_empty() {
        dss_dict.set("Certs", cert_pool.to_array());
    }
    if !crl_pool.refs.is_empty() {
        dss_dict.set("CRLs", crl_pool.to_array());
    }
    if !ocsp_pool.refs.is_empty() {
        dss_dict.set("OCSPs", ocsp_pool.to_array());
    }
    if !vri_dict.is_empty() {
        dss_dict.set("VRI", vri_dict);
    }

    match existing_dss_ref {
        Some(id) => edit.set(id, dss_dict),
        None => {
            let id = edit.add(dss_dict);
            edit.update_root(|root| root.set("DSS", id));
        }
    }
    Ok(())
}

/// Deduplicating pool of indirect streams indexed by SHA-256 of decoded bytes.
struct StreamPool {
    refs: Vec<ObjRef>,
    by_hash: BTreeMap<[u8; 32], ObjRef>,
    seen_refs: HashSet<u32>,
}

impl StreamPool {
    fn from_array(file: &File, dict: &Dict, key: &str) -> Self {
        let mut pool = Self {
            refs: Vec::new(),
            by_hash: BTreeMap::new(),
            seen_refs: HashSet::new(),
        };
        for item in read::array(file, dict, key) {
            let Some(id) = item.as_reference() else {
                continue;
            };
            if !pool.seen_refs.insert(id.number) {
                continue;
            }
            if let Object::Stream(stream) = file.object(id) {
                let data = file.stream_bytes(&stream).data;
                pool.by_hash.entry(sha256(&data)).or_insert(id);
            }
            pool.refs.push(id);
        }
        pool
    }

    fn intern(&mut self, edit: &mut Edit, bytes: &[u8]) -> ObjRef {
        let hash = sha256(bytes);
        if let Some(&existing) = self.by_hash.get(&hash) {
            return existing;
        }
        let id = add_packed_stream(edit, bytes);
        self.by_hash.insert(hash, id);
        self.seen_refs.insert(id.number);
        self.refs.push(id);
        id
    }

    fn to_array(&self) -> Vec<Object> {
        self.refs.iter().map(|&id| Object::Reference(id)).collect()
    }
}

fn add_packed_stream(edit: &mut Edit, bytes: &[u8]) -> ObjRef {
    let mut dict = Dict::new();
    let compressed = encode_flate(bytes, FLATE_LEVEL);
    let stream = if compressed.len() < bytes.len() {
        dict.set("Filter", Object::name("FlateDecode"));
        Stream::new(dict, compressed)
    } else {
        Stream::new(dict, bytes.to_vec())
    };
    edit.add(stream)
}

fn read_raw_streams(file: &File, dict: &Dict, key: &str) -> Vec<Vec<u8>> {
    read::array(file, dict, key)
        .into_iter()
        .filter_map(|item| match file.resolve(&item) {
            Object::Stream(stream) => Some(file.stream_bytes(&stream).data),
            _ => None,
        })
        .collect()
}

fn read_cert_streams(file: &File, dict: &Dict, key: &str) -> Vec<Certificate> {
    read_raw_streams(file, dict, key)
        .into_iter()
        .filter_map(|bytes| Certificate::from_der(&bytes))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::testing;
    use super::*;
    use crate::protect::testing::page_file;

    #[test]
    fn dss_and_vri_round_trip_and_deduplicate() {
        let file = page_file("", "", "");
        let holder = Certificate::from_bytes(&testing::holder().certificate).expect("holder");
        let root = Certificate::from_bytes(&testing::authority().certificate).expect("root");
        let collected = collect_validation(
            &[holder.clone(), root.clone()],
            &[],
            &testing::TestAuthority,
        );
        assert_eq!(collected.certificates.len(), 2);
        assert_eq!(collected.ocsps.len(), 1);

        let key = vri_key(b"sample signature der");
        let mut edit = Edit::new(&file);
        let now = PdfDate::from_unix(testing::NOW);
        merge_dss(&mut edit, &[(key.clone(), collected.clone())], now).expect("merges");
        let updated = edit.commit();

        // Merging a second time with the same bytes should not duplicate DSS streams.
        let mut edit2 = Edit::new(&updated);
        merge_dss(&mut edit2, &[(key.clone(), collected)], now).expect("merges again");
        let updated2 = edit2.commit();

        let read = read_dss(&updated2);
        assert_eq!(read.certificates.len(), 2);
        assert_eq!(read.ocsps.len(), 1);
        assert!(read.vri.contains_key(&key));
        assert_eq!(read.evidence_for(Some(&key)).responses.len(), 1);
    }
}
