//! Fixtures shared by the benchmarks and the conformance runs: the GraphQL
//! documents and schemas, and the YAML configs.

pub mod graphql;
pub mod yaml;

/// graphql-go's validation cases, as the engine's own tests run them (see
/// `build.rs`): rule, name, uses the boxes schema, document, expected errors.
pub mod cases {
    /// The engine's rule names, for the cases' first column.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
    pub enum Rule {
        ArgumentsOfCorrectType,
        DefaultValuesOfCorrectType,
        FieldsOnCorrectType,
        FragmentsOnCompositeTypes,
        KnownArgumentNames,
        KnownDirectives,
        KnownFragmentNames,
        KnownTypeNames,
        LoneAnonymousOperation,
        NoFragmentCycles,
        NoUndefinedVariables,
        NoUnusedFragments,
        NoUnusedVariables,
        OverlappingFieldsCanBeMerged,
        PossibleFragmentSpreads,
        ProvidedNonNullArguments,
        ScalarLeafs,
        UniqueArgumentNames,
        UniqueFragmentNames,
        UniqueInputFieldNames,
        UniqueOperationNames,
        UniqueVariableNames,
        VariablesAreInputTypes,
        VariablesInAllowedPosition,
    }
    use Rule::*;

    include!(concat!(env!("OUT_DIR"), "/cases.rs"));
}
