//! Building the chain from a certificate to a root (RFC 5280, clause 6, in part).

use super::certificate::Certificate;
use super::key::SignatureCheck;
use super::oid;
use super::revocation::{Evidence, RevocationStatus};

/// Certificates in one chain.
const MAX_CHAIN: usize = 12;

/// Signatures checked to find one chain. Certificates in a file can be made to need any number.
const MAX_CHECKS: usize = 200;

/// Where a chain of certificates ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChainEnd {
    /// At one of the roots that the caller supplied.
    SuppliedRoot,
    /// At a certificate that signed itself and that the caller did not supply.
    UnknownRoot,
    /// At a certificate whose issuer is not at hand.
    MissingIssuer,
}

/// Something that speaks against a chain. `index` counts from the holder's certificate, 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ChainProblem {
    /// The certificate was not valid yet.
    NotYetValid {
        /// Which certificate.
        index: usize,
    },
    /// The certificate was no longer valid.
    Expired {
        /// Which certificate.
        index: usize,
    },
    /// The issuer revoked the certificate before the time in question.
    Revoked {
        /// Which certificate.
        index: usize,
    },
    /// The certificate issued another one, but may not.
    NotAnAuthority {
        /// Which certificate.
        index: usize,
    },
    /// More authorities follow than the certificate allows.
    ChainTooLong {
        /// Which certificate.
        index: usize,
    },
    /// The certificate demands something that this library does not know.
    UnknownExtension {
        /// Which certificate.
        index: usize,
    },
    /// The holder's key is not meant for this kind of signature.
    WrongUsage,
    /// The signature on the certificate could not be checked, or is wrong.
    UncheckedSignature {
        /// Which certificate.
        index: usize,
    },
}

/// A chain of certificates and what was found out about it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CertificateChain {
    /// The holder's certificate, then its issuers.
    pub certificates: Vec<Certificate>,
    /// Where the chain ends.
    pub end: ChainEnd,
    /// What speaks against it.
    pub problems: Vec<ChainProblem>,
    /// What is known about the revocation of each certificate. A root has no issuer to ask.
    pub revocation: Vec<RevocationStatus>,
}

impl CertificateChain {
    /// Returns whether the chain leads to a supplied root and nothing speaks against it.
    ///
    /// Without revocation data, [`CertificateChain::revocation`] is unknown, which this does not
    /// count as a problem.
    #[must_use]
    pub fn leads_to_supplied_root(&self) -> bool {
        self.end == ChainEnd::SuppliedRoot && self.problems.is_empty()
    }
}

/// What a key is used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Usage {
    Documents,
    Timestamps,
}

/// Builds the best chain for `holder`. `time` is when it had to be valid.
pub(super) fn build(
    holder: &Certificate,
    pool: &[Certificate],
    roots: &[Certificate],
    evidence: &Evidence,
    time: i64,
    usage: Usage,
) -> CertificateChain {
    let mut search = Search {
        pool,
        roots,
        checks: 0,
    };
    let mut certificates = vec![holder.clone()];
    let end = search.extend(&mut certificates);
    let mut problems = Vec::new();
    let mut revocation = Vec::with_capacity(certificates.len());

    let suits = match usage {
        Usage::Documents => holder.may_sign(),
        Usage::Timestamps => holder.has_extended_usage(oid::USE_TIMESTAMPING),
    };
    if !suits {
        problems.push(ChainProblem::WrongUsage);
    }
    for (index, certificate) in certificates.iter().enumerate() {
        let (not_before, not_after) = certificate.validity();
        if time < not_before {
            problems.push(ChainProblem::NotYetValid { index });
        }
        if time > not_after {
            problems.push(ChainProblem::Expired { index });
        }
        if certificate.has_unknown_critical() {
            problems.push(ChainProblem::UnknownExtension { index });
        }
        if index > 0 {
            // A supplied root may be of a version that has no extensions.
            let is_root = roots.contains(certificate);
            if !certificate.is_authority() && !is_root {
                problems.push(ChainProblem::NotAnAuthority { index });
            }
            let between = (index - 1) as u64;
            if certificate
                .path_length()
                .is_some_and(|length| between > length)
            {
                problems.push(ChainProblem::ChainTooLong { index });
            }
        }
        let status = match certificates.get(index + 1) {
            Some(issuer) => evidence.status(certificate, issuer),
            None => RevocationStatus::Unknown,
        };
        if matches!(status, RevocationStatus::Revoked { since } if since <= time) {
            problems.push(ChainProblem::Revoked { index });
        }
        revocation.push(status);
    }
    if end == ChainEnd::MissingIssuer
        && let Some(last) = certificates.last()
        && pool
            .iter()
            .chain(roots)
            .any(|other| last.names_issuer(other))
    {
        // There is an issuer of the right name, but its key did not make the signature.
        problems.push(ChainProblem::UncheckedSignature {
            index: certificates.len() - 1,
        });
    }
    CertificateChain {
        certificates,
        end,
        problems,
        revocation,
    }
}

struct Search<'a> {
    pool: &'a [Certificate],
    roots: &'a [Certificate],
    checks: usize,
}

impl Search<'_> {
    /// Adds issuers to `chain` until it ends. A way to a supplied root wins over others.
    fn extend(&mut self, chain: &mut Vec<Certificate>) -> ChainEnd {
        let Some(last) = chain.last().cloned() else {
            return ChainEnd::MissingIssuer;
        };
        if self.roots.contains(&last) {
            return ChainEnd::SuppliedRoot;
        }
        if last.is_self_issued() && last.check_signature(&last) == SignatureCheck::Valid {
            return ChainEnd::UnknownRoot;
        }
        let mut best: Option<(ChainEnd, Vec<Certificate>)> = None;
        if chain.len() < MAX_CHAIN {
            for issuer in self.roots.iter().chain(self.pool) {
                if !last.names_issuer(issuer) || chain.contains(issuer) {
                    continue;
                }
                self.checks += 1;
                if self.checks > MAX_CHECKS {
                    break;
                }
                if last.check_signature(issuer) != SignatureCheck::Valid {
                    continue;
                }
                let mut longer = chain.clone();
                longer.push(issuer.clone());
                let end = self.extend(&mut longer);
                if end == ChainEnd::SuppliedRoot {
                    *chain = longer;
                    return end;
                }
                let is_better = match &best {
                    None => true,
                    Some((known, _)) => {
                        *known == ChainEnd::MissingIssuer && end == ChainEnd::UnknownRoot
                    }
                };
                if is_better {
                    best = Some((end, longer));
                }
            }
        }
        match best {
            Some((end, longer)) => {
                *chain = longer;
                end
            }
            None => ChainEnd::MissingIssuer,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing;
    use super::*;

    fn read(issued: &testing::Issued) -> Certificate {
        Certificate::from_bytes(&issued.certificate).expect("a certificate")
    }

    #[test]
    fn a_chain_says_where_it_ends() {
        let holder = read(&testing::holder());
        let root = read(&testing::authority());
        let build = |pool: &[Certificate], roots: &[Certificate], time| {
            let evidence = Evidence::default();
            build(&holder, pool, roots, &evidence, time, Usage::Documents)
        };
        let supplied = build(&[], std::slice::from_ref(&root), testing::NOW);
        assert!(supplied.leads_to_supplied_root(), "{supplied:?}");
        assert_eq!(supplied.certificates.len(), 2);
        let unknown = build(std::slice::from_ref(&root), &[], testing::NOW);
        assert_eq!(unknown.end, ChainEnd::UnknownRoot);
        assert!(!unknown.leads_to_supplied_root());
        assert_eq!(build(&[], &[], testing::NOW).end, ChainEnd::MissingIssuer);
        let late = build(&[], &[root], testing::NOW + 10 * 365 * 86_400);
        assert!(late.problems.contains(&ChainProblem::Expired { index: 0 }));
    }

    #[test]
    fn a_holder_cannot_issue() {
        let holder = read(&testing::holder());
        let root = read(&testing::authority());
        let evidence = Evidence {
            lists: vec![testing::revocation_list(2)],
            responses: Vec::new(),
        };
        let roots = [root];
        let found = build(
            &holder,
            &[],
            &roots,
            &evidence,
            testing::NOW,
            Usage::Timestamps,
        );
        assert_eq!(
            found.problems,
            [ChainProblem::WrongUsage, ChainProblem::Revoked { index: 0 }]
        );
    }
}
