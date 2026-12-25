//! C11: usage observations and specialist metrics.
//!
//! The observation vocabulary, its exact-decimal arithmetic and the C11
//! refusal rules are owned by the published `token-usage-detector` crate. This
//! module keeps the contract path extensions already import
//! (`lico_extension_contracts::usage`) as one re-export, so the host and the
//! detector read the same types rather than a second copy. The contract keeps
//! stamping its own released `licoup.usage-observation.v1` identifier at the
//! extension boundary while the host-neutral owner stamps
//! `metera.usage-observation.v1`; consumers re-stamp the schema field when
//! projecting across the boundary.
//!
//! The rules that shape the vocabulary — a source never names its own binding,
//! a correction is a new revision rather than an offset, and an unknown count
//! is absent rather than zero — are documented and enforced in the owner.
//!
//! A refusal is the owner's [`token_usage_detector::UsageFailure`], not a second
//! failure shape. A consumer that reports through the application vocabulary
//! projects it at its own boundary, keeping the stable code, stage and field;
//! the optional analytics package is that projection.

/// The refusal type every C11 validator in the owner returns.
pub use token_usage_detector::UsageFailure;
pub use token_usage_detector::usage::*;

#[cfg(test)]
mod tests {
    /// The contract keeps publishing its released `licoup.*` identifier at the
    /// extension boundary while the owner stays host-neutral: one observation
    /// vocabulary, one versioned suffix, two boundary stamps. A consumer that
    /// projects between them re-stamps the schema field at its own boundary;
    /// neither side renames the other's published identifier.
    #[test]
    fn the_contract_and_the_host_neutral_owner_share_one_vocabulary() {
        assert_eq!(crate::wire::USAGE, "licoup.usage-observation.v1");
        let owner = token_usage_detector::usage::wire::USAGE;
        assert!(
            !owner.contains("licoup"),
            "the owner must stay host-neutral, got {owner}"
        );
        assert!(
            owner.ends_with(".usage-observation.v1"),
            "owner must publish the same versioned vocabulary, got {owner}"
        );
    }
}
