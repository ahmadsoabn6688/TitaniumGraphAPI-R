//! The cases of graphql-go's rules_*_test.go: rule, name, whether they use the
//! schema with the boxes, document and expected errors.

use super::Rule::{self, *};

type Error = (&'static str, &'static [(u32, u32)]);
pub type Case = (Rule, &'static str, bool, &'static str, &'static [Error]);

#[rustfmt::skip]
pub const CASES: &[Case] = &[
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidValue_GoodIntValue", false, "
        {
          complicatedArgs {
            intArgField(intArg: 2)
          }
        }
    ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidValue_GoodBooleanValue", false, "
        {
          complicatedArgs {
            booleanArgField(booleanArg: true)
          }
        }
    ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidValue_GoodStringValue", false, r#"
        {
          complicatedArgs {
            stringArgField(stringArg: "foo")
          }
        }
    "#, &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidValue_GoodFloatValue", false, "
        {
          complicatedArgs {
            floatArgField(floatArg: 1.1)
          }
        }
    ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidValue_IntIntoFloat", false, "
        {
          complicatedArgs {
            floatArgField(floatArg: 1)
          }
        }
    ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidValue_IntIntoID", false, "
        {
          complicatedArgs {
            idArgField(idArg: 1)
          }
        }
    ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidValue_StringIntoID", false, r#"
        {
          complicatedArgs {
            idArgField(idArg: "someIdString")
          }
        }
    "#, &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidValue_GoodEnumValue", false, "
        {
          dog {
            doesKnowCommand(dogCommand: SIT)
          }
        }
    ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidStringValues_IntIntoString", false, "
        {
          complicatedArgs {
            stringArgField(stringArg: 1)
          }
        }
        ", &[
        (r#"Argument "stringArg" has invalid value 1.
Expected type "String", found 1."#, &[(4, 39)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidStringValues_FloatIntoString", false, "
        {
          complicatedArgs {
            stringArgField(stringArg: 1.0)
          }
        }
        ", &[
        (r#"Argument "stringArg" has invalid value 1.0.
Expected type "String", found 1.0."#, &[(4, 39)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidStringValues_BooleanIntoString", false, "
        {
          complicatedArgs {
            stringArgField(stringArg: true)
          }
        }
        ", &[
        (r#"Argument "stringArg" has invalid value true.
Expected type "String", found true."#, &[(4, 39)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidStringValues_UnquotedStringIntoString", false, "
        {
          complicatedArgs {
            stringArgField(stringArg: BAR)
          }
        }
        ", &[
        (r#"Argument "stringArg" has invalid value BAR.
Expected type "String", found BAR."#, &[(4, 39)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidIntValues_StringIntoInt", false, r#"
        {
          complicatedArgs {
            intArgField(intArg: "3")
          }
        }
        "#, &[
        (r#"Argument "intArg" has invalid value "3".
Expected type "Int", found "3"."#, &[(4, 33)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidIntValues_BigIntIntoInt", false, "
        {
          complicatedArgs {
            intArgField(intArg: 829384293849283498239482938)
          }
        }
        ", &[
        (r#"Argument "intArg" has invalid value 829384293849283498239482938.
Expected type "Int", found 829384293849283498239482938."#, &[(4, 33)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidIntValues_UnquotedStringIntoInt", false, "
        {
          complicatedArgs {
            intArgField(intArg: FOO)
          }
        }
        ", &[
        (r#"Argument "intArg" has invalid value FOO.
Expected type "Int", found FOO."#, &[(4, 33)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidIntValues_SimpleFloatIntoInt", false, "
        {
          complicatedArgs {
            intArgField(intArg: 3.0)
          }
        }
        ", &[
        (r#"Argument "intArg" has invalid value 3.0.
Expected type "Int", found 3.0."#, &[(4, 33)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidIntValues_FloatIntoInt", false, "
        {
          complicatedArgs {
            intArgField(intArg: 3.333)
          }
        }
        ", &[
        (r#"Argument "intArg" has invalid value 3.333.
Expected type "Int", found 3.333."#, &[(4, 33)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidFloatValues_StringIntoFloat", false, r#"
        {
          complicatedArgs {
            floatArgField(floatArg: "3.333")
          }
        }
        "#, &[
        (r#"Argument "floatArg" has invalid value "3.333".
Expected type "Float", found "3.333"."#, &[(4, 37)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidFloatValues_BooleanIntoFloat", false, "
        {
          complicatedArgs {
            floatArgField(floatArg: true)
          }
        }
        ", &[
        (r#"Argument "floatArg" has invalid value true.
Expected type "Float", found true."#, &[(4, 37)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidFloatValues_UnquotedIntoFloat", false, "
        {
          complicatedArgs {
            floatArgField(floatArg: FOO)
          }
        }
        ", &[
        (r#"Argument "floatArg" has invalid value FOO.
Expected type "Float", found FOO."#, &[(4, 37)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidBooleanValues_IntIntoBoolean", false, "
        {
          complicatedArgs {
            booleanArgField(booleanArg: 2)
          }
        }
        ", &[
        (r#"Argument "booleanArg" has invalid value 2.
Expected type "Boolean", found 2."#, &[(4, 41)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidBooleanValues_FloatIntoBoolean", false, "
        {
          complicatedArgs {
            booleanArgField(booleanArg: 1.0)
          }
        }
        ", &[
        (r#"Argument "booleanArg" has invalid value 1.0.
Expected type "Boolean", found 1.0."#, &[(4, 41)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidBooleanValues_StringIntoBoolean", false, r#"
        {
          complicatedArgs {
            booleanArgField(booleanArg: "true")
          }
        }
        "#, &[
        (r#"Argument "booleanArg" has invalid value "true".
Expected type "Boolean", found "true"."#, &[(4, 41)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidBooleanValues_UnquotedStringIntoBoolean", false, "
        {
          complicatedArgs {
            booleanArgField(booleanArg: TRUE)
          }
        }
        ", &[
        (r#"Argument "booleanArg" has invalid value TRUE.
Expected type "Boolean", found TRUE."#, &[(4, 41)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidIDValue_FloatIntoID", false, "
        {
          complicatedArgs {
            idArgField(idArg: 1.0)
          }
        }
        ", &[
        (r#"Argument "idArg" has invalid value 1.0.
Expected type "ID", found 1.0."#, &[(4, 31)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidIDValue_BooleanIntoID", false, "
        {
          complicatedArgs {
            idArgField(idArg: true)
          }
        }
        ", &[
        (r#"Argument "idArg" has invalid value true.
Expected type "ID", found true."#, &[(4, 31)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidIDValue_UnquotedIntoID", false, "
        {
          complicatedArgs {
            idArgField(idArg: SOMETHING)
          }
        }
        ", &[
        (r#"Argument "idArg" has invalid value SOMETHING.
Expected type "ID", found SOMETHING."#, &[(4, 31)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidEnumValue_IntIntoEnum", false, "
        {
          dog {
            doesKnowCommand(dogCommand: 2)
          }
        }
        ", &[
        (r#"Argument "dogCommand" has invalid value 2.
Expected type "DogCommand", found 2."#, &[(4, 41)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidEnumValue_FloatIntoEnum", false, "
        {
          dog {
            doesKnowCommand(dogCommand: 1.0)
          }
        }
        ", &[
        (r#"Argument "dogCommand" has invalid value 1.0.
Expected type "DogCommand", found 1.0."#, &[(4, 41)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidEnumValue_StringIntoEnum", false, r#"
        {
          dog {
            doesKnowCommand(dogCommand: "SIT")
          }
        }
        "#, &[
        (r#"Argument "dogCommand" has invalid value "SIT".
Expected type "DogCommand", found "SIT"."#, &[(4, 41)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidEnumValue_BooleanIntoEnum", false, "
        {
          dog {
            doesKnowCommand(dogCommand: true)
          }
        }
        ", &[
        (r#"Argument "dogCommand" has invalid value true.
Expected type "DogCommand", found true."#, &[(4, 41)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidEnumValue_UnknownEnumValueIntoEnum", false, "
        {
          dog {
            doesKnowCommand(dogCommand: JUGGLE)
          }
        }
        ", &[
        (r#"Argument "dogCommand" has invalid value JUGGLE.
Expected type "DogCommand", found JUGGLE."#, &[(4, 41)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidEnumValue_DifferentCaseEnumValueIntoEnum", false, "
        {
          dog {
            doesKnowCommand(dogCommand: sit)
          }
        }
        ", &[
        (r#"Argument "dogCommand" has invalid value sit.
Expected type "DogCommand", found sit."#, &[(4, 41)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidListValue_GoodListValue", false, r#"
        {
          complicatedArgs {
            stringListArgField(stringListArg: ["one", "two"])
          }
        }
        "#, &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidListValue_EmptyListValue", false, "
        {
          complicatedArgs {
            stringListArgField(stringListArg: [])
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidListValue_SingleValueIntoList", false, r#"
        {
          complicatedArgs {
            stringListArgField(stringListArg: "one")
          }
        }
        "#, &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidListValue_IncorrectItemType", false, r#"
        {
          complicatedArgs {
            stringListArgField(stringListArg: ["one", 2])
          }
        }
        "#, &[
        (r#"Argument "stringListArg" has invalid value ["one", 2].
In element #1: Expected type "String", found 2."#, &[(4, 47)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidListValue_SingleValueOfIncorrentType", false, "
        {
          complicatedArgs {
            stringListArgField(stringListArg: 1)
          }
        }
        ", &[
        (r#"Argument "stringListArg" has invalid value 1.
Expected type "String", found 1."#, &[(4, 47)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidNonNullableValue_ArgOnOptionalArg", false, "
        {
          dog {
            isHousetrained(atOtherHomes: true)
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidNonNullableValue_NoArgOnOptionalArg", false, "
        {
          dog {
            isHousetrained
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidNonNullableValue_MultipleArgs", false, "
        {
          complicatedArgs {
            multipleReqs(req1: 1, req2: 2)
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidNonNullableValue_MultipleArgsReverseOrder", false, "
        {
          complicatedArgs {
            multipleReqs(req2: 2, req1: 1)
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidNonNullableValue_NoArgsOnMultipleOptional", false, "
        {
          complicatedArgs {
            multipleOpts
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidNonNullableValue_OneArgOnMultipleOptional", false, "
        {
          complicatedArgs {
            multipleOpts(opt1: 1)
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidNonNullableValue_SecondArgOnMultipleOptional", false, "
        {
          complicatedArgs {
            multipleOpts(opt2: 1)
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidNonNullableValue_MultipleRequiredsOnMixedList", false, "
        {
          complicatedArgs {
            multipleOptAndReq(req1: 3, req2: 4)
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidNonNullableValue_MultipleRequiredsAndOptionalOnMixedList", false, "
        {
          complicatedArgs {
            multipleOptAndReq(req1: 3, req2: 4, opt1: 5)
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidNonNullableValue_AllRequiredsAndOptionalOnMixedList", false, "
        {
          complicatedArgs {
            multipleOptAndReq(req1: 3, req2: 4, opt1: 5, opt2: 6)
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidNonNullableValue_IncorrectValueType", false, r#"
        {
          complicatedArgs {
            multipleReqs(req2: "two", req1: "one")
          }
        }
        "#, &[
        (r#"Argument "req2" has invalid value "two".
Expected type "Int", found "two"."#, &[(4, 32)]),
        (r#"Argument "req1" has invalid value "one".
Expected type "Int", found "one"."#, &[(4, 45)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidNonNullableValue_IncorrectValueAndMissingArgument", false, r#"
        {
          complicatedArgs {
            multipleReqs(req1: "one")
          }
        }
        "#, &[
        (r#"Argument "req1" has invalid value "one".
Expected type "Int", found "one"."#, &[(4, 32)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidInputObjectValue_OptionalArg_DespiteRequiredFieldInType", false, "
        {
          complicatedArgs {
            complexArgField
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidInputObjectValue_PartialObject_OnlyRequired", false, "
        {
          complicatedArgs {
            complexArgField(complexArg: { requiredField: true })
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidInputObjectValue_PartialObject_RequiredFieldCanBeFalsey", false, "
        {
          complicatedArgs {
            complexArgField(complexArg: { requiredField: false })
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidInputObjectValue_PartialObject_IncludingRequired", false, "
        {
          complicatedArgs {
			  complexArgField(complexArg: { requiredField: false, intField: 4 })
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidInputObjectValue_FullObject", false, r#"
        {
          complicatedArgs {
            complexArgField(complexArg: {
              requiredField: true,
              intField: 4,
              stringField: "foo",
              booleanField: false,
              stringListField: ["one", "two"]
            })
          }
        }
        "#, &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_ValidInputObjectValue_FullObject_WithFieldsInDifferentOrder", false, r#"
        {
          complicatedArgs {
            complexArgField(complexArg: {
              stringListField: ["one", "two"],
              booleanField: false,
              requiredField: true,
              stringField: "foo",
              intField: 4,
            })
          }
        }
        "#, &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidInputObjectValue_PartialObject_MissingRequired", false, "
        {
          complicatedArgs {
            complexArgField(complexArg: { intField: 4 })
          }
        }
        ", &[
        (r#"Argument "complexArg" has invalid value {intField: 4}.
In field "requiredField": Expected "Boolean!", found null."#, &[(4, 41)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidInputObjectValue_PartialObject_InvalidFieldType", false, r#"
        {
          complicatedArgs {
            complexArgField(complexArg: {
              stringListField: ["one", 2],
              requiredField: true,
            })
          }
        }
        "#, &[
        (r#"Argument "complexArg" has invalid value {stringListField: ["one", 2], requiredField: true}.
In field "stringListField": In element #1: Expected type "String", found 2."#, &[(4, 41)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_InvalidInputObjectValue_PartialObject_UnknownFieldArg", false, r#"
        {
          complicatedArgs {
            complexArgField(complexArg: {
              requiredField: true,
              unknownField: "value"
            })
          }
        }
        "#, &[
        (r#"Argument "complexArg" has invalid value {requiredField: true, unknownField: "value"}.
In field "unknownField": Unknown field."#, &[(4, 41)]),
    ]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_DirectiveArguments_WithDirectivesOfValidType", false, "
        {
          dog @include(if: true) {
            name
          }
          human @skip(if: false) {
            name
          }
        }
        ", &[]),
    (ArgumentsOfCorrectType, "ArgValuesOfCorrectType_DirectiveArguments_WithDirectivesWithIncorrectTypes", false, r#"
        {
          dog @include(if: "yes") {
            name @skip(if: ENUM)
          }
        }
        "#, &[
        (r#"Argument "if" has invalid value "yes".
Expected type "Boolean", found "yes"."#, &[(3, 28)]),
        (r#"Argument "if" has invalid value ENUM.
Expected type "Boolean", found ENUM."#, &[(4, 28)]),
    ]),
    (DefaultValuesOfCorrectType, "VariableDefaultValuesOfCorrectType_VariablesWithNoDefaultValues", false, "
      query NullableValues($a: Int, $b: String, $c: ComplexInput) {
        dog { name }
      }
    ", &[]),
    (DefaultValuesOfCorrectType, "VariableDefaultValuesOfCorrectType_RequiredVariablesWithoutDefaultValues", false, "
      query RequiredValues($a: Int!, $b: String!) {
        dog { name }
      }
    ", &[]),
    (DefaultValuesOfCorrectType, "VariableDefaultValuesOfCorrectType_VariablesWithValidDefaultValues", false, r#"
      query WithDefaultValues(
        $a: Int = 1,
        $b: String = "ok",
        $c: ComplexInput = { requiredField: true, intField: 3 }
      ) {
        dog { name }
      }
    "#, &[]),
    (DefaultValuesOfCorrectType, "VariableDefaultValuesOfCorrectType_NoRequiredVariablesWithDefaultValues", false, r#"
      query UnreachableDefaultValues($a: Int! = 3, $b: String! = "default") {
        dog { name }
      }
    "#, &[
        (r#"Variable "$a" of type "Int!" is required and will not use the default value. Perhaps you meant to use type "Int"."#, &[(2, 49)]),
        (r#"Variable "$b" of type "String!" is required and will not use the default value. Perhaps you meant to use type "String"."#, &[(2, 66)]),
    ]),
    (DefaultValuesOfCorrectType, "VariableDefaultValuesOfCorrectType_VariablesWithInvalidDefaultValues", false, r#"
      query InvalidDefaultValues(
        $a: Int = "one",
        $b: String = 4,
        $c: ComplexInput = "notverycomplex"
      ) {
        dog { name }
      }
    "#, &[
        (r#"Variable "$a" has invalid default value: "one".
Expected type "Int", found "one"."#, &[(3, 19)]),
        (r#"Variable "$b" has invalid default value: 4.
Expected type "String", found 4."#, &[(4, 22)]),
        (r#"Variable "$c" has invalid default value: "notverycomplex".
Expected "ComplexInput", found not an object."#, &[(5, 28)]),
    ]),
    (DefaultValuesOfCorrectType, "VariableDefaultValuesOfCorrectType_ComplexVariablesMissingRequiredField", false, "
      query MissingRequiredField($a: ComplexInput = {intField: 3}) {
        dog { name }
      }
    ", &[
        (r#"Variable "$a" has invalid default value: {intField: 3}.
In field "requiredField": Expected "Boolean!", found null."#, &[(2, 53)]),
    ]),
    (DefaultValuesOfCorrectType, "VariableDefaultValuesOfCorrectType_ListVariablesWithInvalidItem", false, r#"
      query InvalidItem($a: [String] = ["one", 2]) {
        dog { name }
      }
    "#, &[
        (r#"Variable "$a" has invalid default value: ["one", 2].
In element #1: Expected type "String", found 2."#, &[(2, 40)]),
    ]),
    (DefaultValuesOfCorrectType, "VariableDefaultValuesOfCorrectType_InvalidNonNull", false, "query($g:e!){a}", &[]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_ObjectFieldSelection", false, "
      fragment objectFieldSelection on Dog {
        __typename
        name
      }
    ", &[]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_AliasedObjectFieldSelection", false, "
      fragment aliasedObjectFieldSelection on Dog {
        tn : __typename
        otherName : name
      }
    ", &[]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_InterfaceFieldSelection", false, "
      fragment interfaceFieldSelection on Pet {
        __typename
        name
      }
    ", &[]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_AliasedInterfaceFieldSelection", false, "
      fragment interfaceFieldSelection on Pet {
        otherName : name
      }
    ", &[]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_LyingAliasSelection", false, "
      fragment lyingAliasSelection on Dog {
        name : nickname
      }
    ", &[]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_IgnoresFieldsOnUnknownType", false, "
      fragment unknownSelection on UnknownType {
        unknownField
      }
    ", &[]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_ReportErrorsWhenTheTypeIsKnownAgain", false, "
      fragment typeKnownAgain on Pet {
        unknown_pet_field {
          ... on Cat {
            unknown_cat_field
          }
        }
      }
    ", &[
        (r#"Cannot query field "unknown_pet_field" on type "Pet"."#, &[(3, 9)]),
        (r#"Cannot query field "unknown_cat_field" on type "Cat"."#, &[(5, 13)]),
    ]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_FieldNotDefinedOnFragment", false, "
      fragment fieldNotDefined on Dog {
        meowVolume
      }
    ", &[
        (r#"Cannot query field "meowVolume" on type "Dog". Did you mean "barkVolume"?"#, &[(3, 9)]),
    ]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_IgnoreDeeplyUnknownField", false, "
      fragment deepFieldNotDefined on Dog {
        unknown_field {
          deeper_unknown_field
        }
      }
    ", &[
        (r#"Cannot query field "unknown_field" on type "Dog"."#, &[(3, 9)]),
    ]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_SubFieldNotDefined", false, "
      fragment subFieldNotDefined on Human {
        pets {
          unknown_field
        }
      }
    ", &[
        (r#"Cannot query field "unknown_field" on type "Pet"."#, &[(4, 11)]),
    ]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_FieldNotDefinedOnInlineFragment", false, "
      fragment fieldNotDefined on Pet {
        ... on Dog {
          meowVolume
        }
      }
    ", &[
        (r#"Cannot query field "meowVolume" on type "Dog". Did you mean "barkVolume"?"#, &[(4, 11)]),
    ]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_AliasedFieldTargetNotDefined", false, "
      fragment aliasedFieldTargetNotDefined on Dog {
        volume : mooVolume
      }
    ", &[
        (r#"Cannot query field "mooVolume" on type "Dog". Did you mean "barkVolume"?"#, &[(3, 9)]),
    ]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_AliasedLyingFieldTargetNotDefined", false, "
      fragment aliasedLyingFieldTargetNotDefined on Dog {
        barkVolume : kawVolume
      }
    ", &[
        (r#"Cannot query field "kawVolume" on type "Dog". Did you mean "barkVolume"?"#, &[(3, 9)]),
    ]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_NotDefinedOnInterface", false, "
      fragment notDefinedOnInterface on Pet {
        tailLength
      }
    ", &[
        (r#"Cannot query field "tailLength" on type "Pet"."#, &[(3, 9)]),
    ]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_DefinedOnImplementorsButNotOnInterface", false, "
      fragment definedOnImplementorsButNotInterface on Pet {
        nickname
      }
    ", &[
        (r#"Cannot query field "nickname" on type "Pet". Did you mean to use an inline fragment on "Cat" or "Dog"?"#, &[(3, 9)]),
    ]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_MetaFieldSelectionOnUnion", false, "
      fragment directFieldSelectionOnUnion on CatOrDog {
        __typename
      }
    ", &[]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_DirectFieldSelectionOnUnion", false, "
      fragment directFieldSelectionOnUnion on CatOrDog {
        directField
      }
    ", &[
        (r#"Cannot query field "directField" on type "CatOrDog"."#, &[(3, 9)]),
    ]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_DefinedImplementorsQueriedOnUnion", false, "
      fragment definedOnImplementorsQueriedOnUnion on CatOrDog {
        name
      }
    ", &[
        (r#"Cannot query field "name" on type "CatOrDog". Did you mean to use an inline fragment on "Being", "Pet", "Canine", "Cat", or "Dog"?"#, &[(3, 9)]),
    ]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_ValidFieldInInlineFragment", false, "
      fragment objectFieldSelection on Pet {
        ... on Dog {
          name
        }
        ... {
          name
        }
      }
    ", &[]),
    (FieldsOnCorrectType, "FieldsOnCorrectType_NilCrash", false, "mutation{o}", &[]),
    (FragmentsOnCompositeTypes, "FragmentsOnCompositeTypes_ObjectIsValidFragmentType", false, "
      fragment validFragment on Dog {
        barks
      }
    ", &[]),
    (FragmentsOnCompositeTypes, "FragmentsOnCompositeTypes_InterfaceIsValidFragmentType", false, "
      fragment validFragment on Pet {
        name
      }
    ", &[]),
    (FragmentsOnCompositeTypes, "FragmentsOnCompositeTypes_ObjectIsValidInlineFragmentType", false, "
      fragment validFragment on Pet {
        ... on Dog {
          barks
        }
      }
    ", &[]),
    (FragmentsOnCompositeTypes, "FragmentsOnCompositeTypes_InlineFragmentWithoutTypeIsValid", false, "
      fragment validFragment on Pet {
        ... {
          name
        }
      }
    ", &[]),
    (FragmentsOnCompositeTypes, "FragmentsOnCompositeTypes_UnionIsValidFragmentType", false, "
      fragment validFragment on CatOrDog {
        __typename
      }
    ", &[]),
    (FragmentsOnCompositeTypes, "FragmentsOnCompositeTypes_ScalarIsInvalidFragmentType", false, "
      fragment scalarFragment on Boolean {
        bad
      }
    ", &[
        (r#"Fragment "scalarFragment" cannot condition on non composite type "Boolean"."#, &[(2, 34)]),
    ]),
    (FragmentsOnCompositeTypes, "FragmentsOnCompositeTypes_EnumIsInvalidFragmentType", false, "
      fragment scalarFragment on FurColor {
        bad
      }
    ", &[
        (r#"Fragment "scalarFragment" cannot condition on non composite type "FurColor"."#, &[(2, 34)]),
    ]),
    (FragmentsOnCompositeTypes, "FragmentsOnCompositeTypes_InputObjectIsInvalidFragmentType", false, "
      fragment inputFragment on ComplexInput {
        stringField
      }
    ", &[
        (r#"Fragment "inputFragment" cannot condition on non composite type "ComplexInput"."#, &[(2, 33)]),
    ]),
    (FragmentsOnCompositeTypes, "FragmentsOnCompositeTypes_ScalarIsInvalidInlineFragmentType", false, "
      fragment invalidFragment on Pet {
        ... on String {
          barks
        }
      }
    ", &[
        (r#"Fragment cannot condition on non composite type "String"."#, &[(3, 16)]),
    ]),
    (KnownArgumentNames, "KnownArgumentNames_SingleArgIsKnown", false, "
      fragment argOnRequiredArg on Dog {
        doesKnowCommand(dogCommand: SIT)
      }
    ", &[]),
    (KnownArgumentNames, "KnownArgumentNames_MultipleArgsAreKnown", false, "
      fragment multipleArgs on ComplicatedArgs {
        multipleReqs(req1: 1, req2: 2)
      }
    ", &[]),
    (KnownArgumentNames, "KnownArgumentNames_IgnoresArgsOfUnknownFields", false, "
      fragment argOnUnknownField on Dog {
        unknownField(unknownArg: SIT)
      }
    ", &[]),
    (KnownArgumentNames, "KnownArgumentNames_MultipleArgsInReverseOrderAreKnown", false, "
      fragment multipleArgsReverseOrder on ComplicatedArgs {
        multipleReqs(req2: 2, req1: 1)
      }
    ", &[]),
    (KnownArgumentNames, "KnownArgumentNames_NoArgsOnOptionalArg", false, "
      fragment noArgOnOptionalArg on Dog {
        isHousetrained
      }
    ", &[]),
    (KnownArgumentNames, "KnownArgumentNames_ArgsAreKnownDeeply", false, "
      {
        dog {
          doesKnowCommand(dogCommand: SIT)
        }
        human {
          pet {
            ... on Dog {
              doesKnowCommand(dogCommand: SIT)
            }
          }
        }
      }
    ", &[]),
    (KnownArgumentNames, "KnownArgumentNames_DirectiveArgsAreKnown", false, "
      {
        dog @skip(if: true)
      }
    ", &[]),
    (KnownArgumentNames, "KnownArgumentNames_UndirectiveArgsAreInvalid", false, "
      {
        dog @skip(unless: true)
      }
    ", &[
        (r#"Unknown argument "unless" on directive "@skip"."#, &[(3, 19)]),
    ]),
    (KnownArgumentNames, "KnownArgumentNames_UndirectiveArgsAreInvalidWithSuggestion", false, "
      {
        dog @skip(of: true)
      }
    ", &[
        (r#"Unknown argument "of" on directive "@skip". Did you mean "if"?"#, &[(3, 19)]),
    ]),
    (KnownArgumentNames, "KnownArgumentNames_InvalidArgName", false, "
      fragment invalidArgName on Dog {
        doesKnowCommand(unknown: true)
      }
    ", &[
        (r#"Unknown argument "unknown" on field "doesKnowCommand" of type "Dog"."#, &[(3, 25)]),
    ]),
    (KnownArgumentNames, "KnownArgumentNames_UnknownArgsAmongstKnownArgs", false, "
      fragment oneGoodArgOneInvalidArg on Dog {
        doesKnowCommand(whoknows: 1, dogCommand: SIT, unknown: true)
      }
    ", &[
        (r#"Unknown argument "whoknows" on field "doesKnowCommand" of type "Dog"."#, &[(3, 25)]),
        (r#"Unknown argument "unknown" on field "doesKnowCommand" of type "Dog"."#, &[(3, 55)]),
    ]),
    (KnownArgumentNames, "KnownArgumentNames_UnknownArgsAmongstKnownArgsWithSuggestions", false, "
      fragment oneGoodArgOneInvalidArg on Dog {
        doesKnowCommand(ddogCommand: SIT,)
      }
    ", &[
        (r#"Unknown argument "ddogCommand" on field "doesKnowCommand" of type "Dog". Did you mean "dogCommand" or "nextDogCommand"?"#, &[(3, 25)]),
    ]),
    (KnownArgumentNames, "KnownArgumentNames_UnknownArgsDeeply", false, "
      {
        dog {
          doesKnowCommand(unknown: true)
        }
        human {
          pet {
            ... on Dog {
              doesKnowCommand(unknown: true)
            }
          }
        }
      }
    ", &[
        (r#"Unknown argument "unknown" on field "doesKnowCommand" of type "Dog"."#, &[(4, 27)]),
        (r#"Unknown argument "unknown" on field "doesKnowCommand" of type "Dog"."#, &[(9, 31)]),
    ]),
    (KnownDirectives, "KnownDirectives_WithNoDirectives", false, "
      query Foo {
        name
        ...Frag
      }

      fragment Frag on Dog {
        name
      }
    ", &[]),
    (KnownDirectives, "KnownDirectives_WithKnownDirective", false, "
      {
        dog @include(if: true) {
          name
        }
        human @skip(if: false) {
          name
        }
      }
    ", &[]),
    (KnownDirectives, "KnownDirectives_WithUnknownDirective", false, r#"
      {
        dog @unknown(directive: "value") {
          name
        }
      }
    "#, &[
        (r#"Unknown directive "unknown"."#, &[(3, 13)]),
    ]),
    (KnownDirectives, "KnownDirectives_WithManyUnknownDirectives", false, r#"
      {
        dog @unknown(directive: "value") {
          name
        }
        human @unknown(directive: "value") {
          name
          pets @unknown(directive: "value") {
            name
          }
        }
      }
    "#, &[
        (r#"Unknown directive "unknown"."#, &[(3, 13)]),
        (r#"Unknown directive "unknown"."#, &[(6, 15)]),
        (r#"Unknown directive "unknown"."#, &[(8, 16)]),
    ]),
    (KnownFragmentNames, "KnownFragmentNames_KnownFragmentNamesAreValid", false, "
      {
        human(id: 4) {
          ...HumanFields1
          ... on Human {
            ...HumanFields2
          }
          ... {
            name
          }
        }
      }
      fragment HumanFields1 on Human {
        name
        ...HumanFields3
      }
      fragment HumanFields2 on Human {
        name
      }
      fragment HumanFields3 on Human {
        name
      }
    ", &[]),
    (KnownFragmentNames, "KnownFragmentNames_UnknownFragmentNamesAreInvalid", false, "
      {
        human(id: 4) {
          ...UnknownFragment1
          ... on Human {
            ...UnknownFragment2
          }
        }
      }
      fragment HumanFields on Human {
        name
        ...UnknownFragment3
      }
    ", &[
        (r#"Unknown fragment "UnknownFragment1"."#, &[(4, 14)]),
        (r#"Unknown fragment "UnknownFragment2"."#, &[(6, 16)]),
        (r#"Unknown fragment "UnknownFragment3"."#, &[(12, 12)]),
    ]),
    (KnownTypeNames, "KnownTypeNames_KnownTypeNamesAreValid", false, "
      query Foo($var: String, $required: [String!]!) {
        user(id: 4) {
          pets { ... on Pet { name }, ...PetFields, ... { name } }
        }
      }
      fragment PetFields on Pet {
        name
      }
    ", &[]),
    (KnownTypeNames, "KnownTypeNames_UnknownTypeNamesAreInValid", false, "
      query Foo($var: JumbledUpLetters) {
        user(id: 4) {
          name
          pets { ... on Badger { name }, ...PetFields }
        }
      }
      fragment PetFields on Peettt {
        name
      }
    ", &[
        (r#"Unknown type "JumbledUpLetters"."#, &[(2, 23)]),
        (r#"Unknown type "Badger"."#, &[(5, 25)]),
        (r#"Unknown type "Peettt". Did you mean "Pet"?"#, &[(8, 29)]),
    ]),
    (KnownTypeNames, "KnownTypeNames_IgnoresTypeDefinitions", false, "
      type NotInTheSchema {
        field: FooBar
      }
      interface FooBar {
        field: NotInTheSchema
      }
      union U = A | B
      input Blob {
        field: UnknownType
      }
      query Foo($var: NotInTheSchema) {
        user(id: $var) {
          id
        }
      }
    ", &[
        (r#"Unknown type "NotInTheSchema"."#, &[(12, 23)]),
    ]),
    (LoneAnonymousOperation, "AnonymousOperationMustBeAlone_NoOperations", false, "
      fragment fragA on Type {
        field
      }
    ", &[]),
    (LoneAnonymousOperation, "AnonymousOperationMustBeAlone_OneAnonOperation", false, "
      {
        field
      }
    ", &[]),
    (LoneAnonymousOperation, "AnonymousOperationMustBeAlone_MultipleNamedOperations", false, "
      query Foo {
        field
      }

      query Bar {
        field
      }
    ", &[]),
    (LoneAnonymousOperation, "AnonymousOperationMustBeAlone_AnonOperationWithFragment", false, "
      {
        ...Foo
      }
      fragment Foo on Type {
        field
      }
    ", &[]),
    (LoneAnonymousOperation, "AnonymousOperationMustBeAlone_MultipleAnonOperations", false, "
      {
        fieldA
      }
      {
        fieldB
      }
    ", &[
        ("This anonymous operation must be the only defined operation.", &[(2, 7)]),
        ("This anonymous operation must be the only defined operation.", &[(5, 7)]),
    ]),
    (LoneAnonymousOperation, "AnonymousOperationMustBeAlone_AnonOperationWithAMutation", false, "
      {
        fieldA
      }
      mutation Foo {
        fieldB
      }
    ", &[
        ("This anonymous operation must be the only defined operation.", &[(2, 7)]),
    ]),
    (LoneAnonymousOperation, "AnonymousOperationMustBeAlone_AnonOperationWithASubscription", false, "
      {
        fieldA
      }
      mutation Foo {
        fieldB
      }
    ", &[
        ("This anonymous operation must be the only defined operation.", &[(2, 7)]),
    ]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_SingleReferenceIsValid", false, "
      fragment fragA on Dog { ...fragB }
      fragment fragB on Dog { name }
    ", &[]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_SpreadingTwiceIsNotCircular", false, "
      fragment fragA on Dog { ...fragB, ...fragB }
      fragment fragB on Dog { name }
    ", &[]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_SpreadingTwiceIndirectlyIsNotCircular", false, "
      fragment fragA on Dog { ...fragB, ...fragC }
      fragment fragB on Dog { ...fragC }
      fragment fragC on Dog { name }
    ", &[]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_DoubleSpreadWithinAbstractTypes", false, "
      fragment nameFragment on Pet {
        ... on Dog { name }
        ... on Cat { name }
      }

      fragment spreadsInAnon on Pet {
        ... on Dog { ...nameFragment }
        ... on Cat { ...nameFragment }
      }
    ", &[]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_DoesNotFalsePositiveOnUnknownFragment", false, "
      fragment nameFragment on Pet {
        ...UnknownFragment
      }
    ", &[]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_SpreadingRecursivelyWithinFieldFails", false, "
      fragment fragA on Human { relatives { ...fragA } },
    ", &[
        (r#"Cannot spread fragment "fragA" within itself."#, &[(2, 45)]),
    ]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_NoSpreadingItselfDirectly", false, "
      fragment fragA on Dog { ...fragA }
    ", &[
        (r#"Cannot spread fragment "fragA" within itself."#, &[(2, 31)]),
    ]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_NoSpreadingItselfDirectlyWithinInlineFragment", false, "
      fragment fragA on Pet {
        ... on Dog {
          ...fragA
        }
      }
    ", &[
        (r#"Cannot spread fragment "fragA" within itself."#, &[(4, 11)]),
    ]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_NoSpreadingItselfIndirectly", false, "
      fragment fragA on Dog { ...fragB }
      fragment fragB on Dog { ...fragA }
    ", &[
        (r#"Cannot spread fragment "fragA" within itself via fragB."#, &[(2, 31), (3, 31)]),
    ]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_NoSpreadingItselfIndirectlyReportsOppositeOrder", false, "
      fragment fragB on Dog { ...fragA }
      fragment fragA on Dog { ...fragB }
    ", &[
        (r#"Cannot spread fragment "fragB" within itself via fragA."#, &[(2, 31), (3, 31)]),
    ]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_NoSpreadingItselfIndirectlyWithinInlineFragment", false, "
      fragment fragA on Pet {
        ... on Dog {
          ...fragB
        }
      }
      fragment fragB on Pet {
        ... on Dog {
          ...fragA
        }
      }
    ", &[
        (r#"Cannot spread fragment "fragA" within itself via fragB."#, &[(4, 11), (9, 11)]),
    ]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_NoSpreadingItselfDeeply", false, "
      fragment fragA on Dog { ...fragB }
      fragment fragB on Dog { ...fragC }
      fragment fragC on Dog { ...fragO }
      fragment fragX on Dog { ...fragY }
      fragment fragY on Dog { ...fragZ }
      fragment fragZ on Dog { ...fragO }
      fragment fragO on Dog { ...fragP }
      fragment fragP on Dog { ...fragA, ...fragX }
    ", &[
        (r#"Cannot spread fragment "fragA" within itself via fragB, fragC, fragO, fragP."#, &[(2, 31), (3, 31), (4, 31), (8, 31), (9, 31)]),
        (r#"Cannot spread fragment "fragO" within itself via fragP, fragX, fragY, fragZ."#, &[(8, 31), (9, 41), (5, 31), (6, 31), (7, 31)]),
    ]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_NoSpreadingItselfDeeplyTwoPaths", false, "
      fragment fragA on Dog { ...fragB, ...fragC }
      fragment fragB on Dog { ...fragA }
      fragment fragC on Dog { ...fragA }
    ", &[
        (r#"Cannot spread fragment "fragA" within itself via fragB."#, &[(2, 31), (3, 31)]),
        (r#"Cannot spread fragment "fragA" within itself via fragC."#, &[(2, 41), (4, 31)]),
    ]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_NoSpreadingItselfDeeplyTwoPaths_AltTraverseOrder", false, "
      fragment fragA on Dog { ...fragC }
      fragment fragB on Dog { ...fragC }
      fragment fragC on Dog { ...fragA, ...fragB }
    ", &[
        (r#"Cannot spread fragment "fragA" within itself via fragC."#, &[(2, 31), (4, 31)]),
        (r#"Cannot spread fragment "fragC" within itself via fragB."#, &[(4, 41), (3, 31)]),
    ]),
    (NoFragmentCycles, "NoCircularFragmentSpreads_NoSpreadingItselfDeeplyAndImmediately", false, "
      fragment fragA on Dog { ...fragB }
      fragment fragB on Dog { ...fragB, ...fragC }
      fragment fragC on Dog { ...fragA, ...fragB }
    ", &[
        (r#"Cannot spread fragment "fragB" within itself."#, &[(3, 31)]),
        (r#"Cannot spread fragment "fragA" within itself via fragB, fragC."#, &[(2, 31), (3, 41), (4, 31)]),
        (r#"Cannot spread fragment "fragB" within itself via fragC."#, &[(3, 41), (4, 41)]),
    ]),
    (NoUndefinedVariables, "NoUndefinedVariables_AllVariablesDefined", false, "
      query Foo($a: String, $b: String, $c: String) {
        field(a: $a, b: $b, c: $c)
      }
    ", &[]),
    (NoUndefinedVariables, "NoUndefinedVariables_AllVariablesDeeplyDefined", false, "
      query Foo($a: String, $b: String, $c: String) {
        field(a: $a) {
          field(b: $b) {
            field(c: $c)
          }
        }
      }
    ", &[]),
    (NoUndefinedVariables, "NoUndefinedVariables_AllVariablesDeeplyDefinedInInlineFragmentsDefined", false, "
      query Foo($a: String, $b: String, $c: String) {
        ... on Type {
          field(a: $a) {
            field(b: $b) {
              ... on Type {
                field(c: $c)
              }
            }
          }
        }
      }
    ", &[]),
    (NoUndefinedVariables, "NoUndefinedVariables_AllVariablesInFragmentsDeeplyDefined", false, "
      query Foo($a: String, $b: String, $c: String) {
        ...FragA
      }
      fragment FragA on Type {
        field(a: $a) {
          ...FragB
        }
      }
      fragment FragB on Type {
        field(b: $b) {
          ...FragC
        }
      }
      fragment FragC on Type {
        field(c: $c)
      }
    ", &[]),
    (NoUndefinedVariables, "NoUndefinedVariables_VariablesWithinSingleFragmentDefinedInMultipleOperations", false, "
      query Foo($a: String) {
        ...FragA
      }
      query Bar($a: String) {
        ...FragA
      }
      fragment FragA on Type {
        field(a: $a)
      }
    ", &[]),
    (NoUndefinedVariables, "NoUndefinedVariables_VariableWithinFragmentsDefinedInOperations", false, "
      query Foo($a: String) {
        ...FragA
      }
      query Bar($b: String) {
        ...FragB
      }
      fragment FragA on Type {
        field(a: $a)
      }
      fragment FragB on Type {
        field(b: $b)
      }
    ", &[]),
    (NoUndefinedVariables, "NoUndefinedVariables_VariableWithinRecursiveFragmentDefined", false, "
      query Foo($a: String) {
        ...FragA
      }
      fragment FragA on Type {
        field(a: $a) {
          ...FragA
        }
      }
    ", &[]),
    (NoUndefinedVariables, "NoUndefinedVariables_VariableNotDefined", false, "
      query Foo($a: String, $b: String, $c: String) {
        field(a: $a, b: $b, c: $c, d: $d)
      }
    ", &[
        (r#"Variable "$d" is not defined by operation "Foo"."#, &[(3, 39), (2, 7)]),
    ]),
    (NoUndefinedVariables, "NoUndefinedVariables_VariableNotDefinedByUnnamedQuery", false, "
      {
        field(a: $a)
      }
    ", &[
        (r#"Variable "$a" is not defined."#, &[(3, 18), (2, 7)]),
    ]),
    (NoUndefinedVariables, "NoUndefinedVariables_MultipleVariablesNotDefined", false, "
      query Foo($b: String) {
        field(a: $a, b: $b, c: $c)
      }
    ", &[
        (r#"Variable "$a" is not defined by operation "Foo"."#, &[(3, 18), (2, 7)]),
        (r#"Variable "$c" is not defined by operation "Foo"."#, &[(3, 32), (2, 7)]),
    ]),
    (NoUndefinedVariables, "NoUndefinedVariables_VariableInFragmentNotDefinedByUnnamedQuery", false, "
      {
        ...FragA
      }
      fragment FragA on Type {
        field(a: $a)
      }
    ", &[
        (r#"Variable "$a" is not defined."#, &[(6, 18), (2, 7)]),
    ]),
    (NoUndefinedVariables, "NoUndefinedVariables_VariableInFragmentNotDefinedByOperation", false, "
      query Foo($a: String, $b: String) {
        ...FragA
      }
      fragment FragA on Type {
        field(a: $a) {
          ...FragB
        }
      }
      fragment FragB on Type {
        field(b: $b) {
          ...FragC
        }
      }
      fragment FragC on Type {
        field(c: $c)
      }
    ", &[
        (r#"Variable "$c" is not defined by operation "Foo"."#, &[(16, 18), (2, 7)]),
    ]),
    (NoUndefinedVariables, "NoUndefinedVariables_MultipleVariablesInFragmentsNotDefined", false, "
      query Foo($b: String) {
        ...FragA
      }
      fragment FragA on Type {
        field(a: $a) {
          ...FragB
        }
      }
      fragment FragB on Type {
        field(b: $b) {
          ...FragC
        }
      }
      fragment FragC on Type {
        field(c: $c)
      }
    ", &[
        (r#"Variable "$a" is not defined by operation "Foo"."#, &[(6, 18), (2, 7)]),
        (r#"Variable "$c" is not defined by operation "Foo"."#, &[(16, 18), (2, 7)]),
    ]),
    (NoUndefinedVariables, "NoUndefinedVariables_SingleVariableInFragmentNotDefinedByMultipleOperations", false, "
      query Foo($a: String) {
        ...FragAB
      }
      query Bar($a: String) {
        ...FragAB
      }
      fragment FragAB on Type {
        field(a: $a, b: $b)
      }
    ", &[
        (r#"Variable "$b" is not defined by operation "Foo"."#, &[(9, 25), (2, 7)]),
        (r#"Variable "$b" is not defined by operation "Bar"."#, &[(9, 25), (5, 7)]),
    ]),
    (NoUndefinedVariables, "NoUndefinedVariables_VariablesInFragmentNotDefinedByMultipleOperations", false, "
      query Foo($b: String) {
        ...FragAB
      }
      query Bar($a: String) {
        ...FragAB
      }
      fragment FragAB on Type {
        field(a: $a, b: $b)
      }
    ", &[
        (r#"Variable "$a" is not defined by operation "Foo"."#, &[(9, 18), (2, 7)]),
        (r#"Variable "$b" is not defined by operation "Bar"."#, &[(9, 25), (5, 7)]),
    ]),
    (NoUndefinedVariables, "NoUndefinedVariables_VariableInFragmentUsedByOtherOperation", false, "
      query Foo($b: String) {
        ...FragA
      }
      query Bar($a: String) {
        ...FragB
      }
      fragment FragA on Type {
        field(a: $a)
      }
      fragment FragB on Type {
        field(b: $b)
      }
    ", &[
        (r#"Variable "$a" is not defined by operation "Foo"."#, &[(9, 18), (2, 7)]),
        (r#"Variable "$b" is not defined by operation "Bar"."#, &[(12, 18), (5, 7)]),
    ]),
    (NoUndefinedVariables, "NoUndefinedVariables_VaMultipleUndefinedVariablesProduceMultipleErrors", false, "
      query Foo($b: String) {
        ...FragAB
      }
      query Bar($a: String) {
        ...FragAB
      }
      fragment FragAB on Type {
        field1(a: $a, b: $b)
        ...FragC
        field3(a: $a, b: $b)
      }
      fragment FragC on Type {
        field2(c: $c)
      }
    ", &[
        (r#"Variable "$a" is not defined by operation "Foo"."#, &[(9, 19), (2, 7)]),
        (r#"Variable "$c" is not defined by operation "Foo"."#, &[(14, 19), (2, 7)]),
        (r#"Variable "$a" is not defined by operation "Foo"."#, &[(11, 19), (2, 7)]),
        (r#"Variable "$b" is not defined by operation "Bar"."#, &[(9, 26), (5, 7)]),
        (r#"Variable "$c" is not defined by operation "Bar"."#, &[(14, 19), (5, 7)]),
        (r#"Variable "$b" is not defined by operation "Bar"."#, &[(11, 26), (5, 7)]),
    ]),
    (NoUnusedFragments, "NoUnusedFragments_AllFragmentNamesAreUsed", false, "
      {
        human(id: 4) {
          ...HumanFields1
          ... on Human {
            ...HumanFields2
          }
        }
      }
      fragment HumanFields1 on Human {
        name
        ...HumanFields3
      }
      fragment HumanFields2 on Human {
        name
      }
      fragment HumanFields3 on Human {
        name
      }
    ", &[]),
    (NoUnusedFragments, "NoUnusedFragments_AllFragmentNamesAreUsedByMultipleOperations", false, "
      query Foo {
        human(id: 4) {
          ...HumanFields1
        }
      }
      query Bar {
        human(id: 4) {
          ...HumanFields2
        }
      }
      fragment HumanFields1 on Human {
        name
        ...HumanFields3
      }
      fragment HumanFields2 on Human {
        name
      }
      fragment HumanFields3 on Human {
        name
      }
    ", &[]),
    (NoUnusedFragments, "NoUnusedFragments_ContainsUnknownFragments", false, "
      query Foo {
        human(id: 4) {
          ...HumanFields1
        }
      }
      query Bar {
        human(id: 4) {
          ...HumanFields2
        }
      }
      fragment HumanFields1 on Human {
        name
        ...HumanFields3
      }
      fragment HumanFields2 on Human {
        name
      }
      fragment HumanFields3 on Human {
        name
      }
      fragment Unused1 on Human {
        name
      }
      fragment Unused2 on Human {
        name
      }
    ", &[
        (r#"Fragment "Unused1" is never used."#, &[(22, 7)]),
        (r#"Fragment "Unused2" is never used."#, &[(25, 7)]),
    ]),
    (NoUnusedFragments, "NoUnusedFragments_ContainsUnknownFragmentsWithRefCycle", false, "
      query Foo {
        human(id: 4) {
          ...HumanFields1
        }
      }
      query Bar {
        human(id: 4) {
          ...HumanFields2
        }
      }
      fragment HumanFields1 on Human {
        name
        ...HumanFields3
      }
      fragment HumanFields2 on Human {
        name
      }
      fragment HumanFields3 on Human {
        name
      }
      fragment Unused1 on Human {
        name
        ...Unused2
      }
      fragment Unused2 on Human {
        name
        ...Unused1
      }
    ", &[
        (r#"Fragment "Unused1" is never used."#, &[(22, 7)]),
        (r#"Fragment "Unused2" is never used."#, &[(26, 7)]),
    ]),
    (NoUnusedFragments, "NoUnusedFragments_ContainsUnknownAndUndefFragments", false, "
      query Foo {
        human(id: 4) {
          ...bar
        }
      }
      fragment foo on Human {
        name
      }
    ", &[
        (r#"Fragment "foo" is never used."#, &[(7, 7)]),
    ]),
    (NoUnusedVariables, "NoUnusedVariables_UsesAllVariables", false, "
      query ($a: String, $b: String, $c: String) {
        field(a: $a, b: $b, c: $c)
      }
    ", &[]),
    (NoUnusedVariables, "NoUnusedVariables_UsesAllVariablesDeeply", false, "
      query Foo($a: String, $b: String, $c: String) {
        field(a: $a) {
          field(b: $b) {
            field(c: $c)
          }
        }
      }
    ", &[]),
    (NoUnusedVariables, "NoUnusedVariables_UsesAllVariablesDeeplyInInlineFragments", false, "
      query Foo($a: String, $b: String, $c: String) {
        ... on Type {
          field(a: $a) {
            field(b: $b) {
              ... on Type {
                field(c: $c)
              }
            }
          }
        }
      }
    ", &[]),
    (NoUnusedVariables, "NoUnusedVariables_UsesAllVariablesInFragments", false, "
      query Foo($a: String, $b: String, $c: String) {
        ...FragA
      }
      fragment FragA on Type {
        field(a: $a) {
          ...FragB
        }
      }
      fragment FragB on Type {
        field(b: $b) {
          ...FragC
        }
      }
      fragment FragC on Type {
        field(c: $c)
      }
    ", &[]),
    (NoUnusedVariables, "NoUnusedVariables_VariableUsedByFragmentInMultipleOperations", false, "
      query Foo($a: String) {
        ...FragA
      }
      query Bar($b: String) {
        ...FragB
      }
      fragment FragA on Type {
        field(a: $a)
      }
      fragment FragB on Type {
        field(b: $b)
      }
    ", &[]),
    (NoUnusedVariables, "NoUnusedVariables_VariableUsedByRecursiveFragment", false, "
      query Foo($a: String) {
        ...FragA
      }
      fragment FragA on Type {
        field(a: $a) {
          ...FragA
        }
      }
    ", &[]),
    (NoUnusedVariables, "NoUnusedVariables_VariableNotUsed", false, "
      query ($a: String, $b: String, $c: String) {
        field(a: $a, b: $b)
      }
    ", &[
        (r#"Variable "$c" is never used."#, &[(2, 38)]),
    ]),
    (NoUnusedVariables, "NoUnusedVariables_MultipleVariablesNotUsed", false, "
      query Foo($a: String, $b: String, $c: String) {
        field(b: $b)
      }
    ", &[
        (r#"Variable "$a" is never used in operation "Foo"."#, &[(2, 17)]),
        (r#"Variable "$c" is never used in operation "Foo"."#, &[(2, 41)]),
    ]),
    (NoUnusedVariables, "NoUnusedVariables_VariableNotUsedInFragments", false, "
      query Foo($a: String, $b: String, $c: String) {
        ...FragA
      }
      fragment FragA on Type {
        field(a: $a) {
          ...FragB
        }
      }
      fragment FragB on Type {
        field(b: $b) {
          ...FragC
        }
      }
      fragment FragC on Type {
        field
      }
    ", &[
        (r#"Variable "$c" is never used in operation "Foo"."#, &[(2, 41)]),
    ]),
    (NoUnusedVariables, "NoUnusedVariables_MultipleVariablesNotUsed2", false, "
      query Foo($a: String, $b: String, $c: String) {
        ...FragA
      }
      fragment FragA on Type {
        field {
          ...FragB
        }
      }
      fragment FragB on Type {
        field(b: $b) {
          ...FragC
        }
      }
      fragment FragC on Type {
        field
      }
    ", &[
        (r#"Variable "$a" is never used in operation "Foo"."#, &[(2, 17)]),
        (r#"Variable "$c" is never used in operation "Foo"."#, &[(2, 41)]),
    ]),
    (NoUnusedVariables, "NoUnusedVariables_VariableNotUsedByUnreferencedFragment", false, "
      query Foo($b: String) {
        ...FragA
      }
      fragment FragA on Type {
        field(a: $a)
      }
      fragment FragB on Type {
        field(b: $b)
      }
    ", &[
        (r#"Variable "$b" is never used in operation "Foo"."#, &[(2, 17)]),
    ]),
    (NoUnusedVariables, "NoUnusedVariables_VariableNotUsedByFragmentUsedByOtherOperation", false, "
      query Foo($b: String) {
        ...FragA
      }
      query Bar($a: String) {
        ...FragB
      }
      fragment FragA on Type {
        field(a: $a)
      }
      fragment FragB on Type {
        field(b: $b)
      }
    ", &[
        (r#"Variable "$b" is never used in operation "Foo"."#, &[(2, 17)]),
        (r#"Variable "$a" is never used in operation "Bar"."#, &[(5, 17)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_UniqueFields", false, "
      fragment uniqueFields on Dog {
        name
        nickname
      }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_IdenticalFields", false, "
      fragment mergeIdenticalFields on Dog {
        name
        name
      }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_IdenticalFieldsWithIdenticalArgs", false, "
      fragment mergeIdenticalFieldsWithIdenticalArgs on Dog {
        doesKnowCommand(dogCommand: SIT)
        doesKnowCommand(dogCommand: SIT)
      }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_IdenticalFieldsWithMultipleIdenticalArgs", false, "
      fragment mergeIdenticalFieldsWithIdenticalArgs on Dog {
        doesKnowCommand(dogCommand: SIT nextDogCommand: DOWN)
        doesKnowCommand(dogCommand: SIT nextDogCommand: DOWN)
      }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_IdenticalFieldsWithIdenticalDirectives", false, "
      fragment mergeSameFieldsWithSameDirectives on Dog {
        name @include(if: true)
        name @include(if: true)
      }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_DifferentArgsWithDifferentAliases", false, "
      fragment differentArgsWithDifferentAliases on Dog {
        knowsSit: doesKnowCommand(dogCommand: SIT)
        knowsDown: doesKnowCommand(dogCommand: DOWN)
      }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_DifferentDirectivesWithDifferentAliases", false, "
      fragment differentDirectivesWithDifferentAliases on Dog {
        nameIfTrue: name @include(if: true)
        nameIfFalse: name @include(if: false)
      }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_DifferentSkipIncludeDirectivesAccepted", false, "
      fragment differentDirectivesWithDifferentAliases on Dog {
        name @include(if: true)
        name @include(if: false)
      }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_SameAliasesWithDifferentFieldTargets", false, "
      fragment sameAliasesWithDifferentFieldTargets on Dog {
        fido: name
        fido: nickname
      }
    ", &[
        (r#"Fields "fido" conflict because name and nickname are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(3, 9), (4, 9)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_SameAliasesAllowedOnNonOverlappingFields", false, "
      fragment sameAliasesWithDifferentFieldTargets on Pet {
        ... on Dog {
          name
        }
        ... on Cat {
          name: nickname
        }
      }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_AliasMaskingDirectFieldAccess", false, "
      fragment aliasMaskingDirectFieldAccess on Dog {
        name: nickname
        name
      }
    ", &[
        (r#"Fields "name" conflict because nickname and name are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(3, 9), (4, 9)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_DifferentArgs_SecondAddsAnArgument", false, "
      fragment conflictingArgs on Dog {
        doesKnowCommand
        doesKnowCommand(dogCommand: HEEL)
      }
    ", &[
        (r#"Fields "doesKnowCommand" conflict because they have differing arguments. Use different aliases on the fields to fetch both if this was intentional."#, &[(3, 9), (4, 9)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_DifferentArgs_SecondMissingAnArgument", false, "
      fragment conflictingArgs on Dog {
        doesKnowCommand(dogCommand: SIT)
        doesKnowCommand
      }
    ", &[
        (r#"Fields "doesKnowCommand" conflict because they have differing arguments. Use different aliases on the fields to fetch both if this was intentional."#, &[(3, 9), (4, 9)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ConflictingArgs", false, "
      fragment conflictingArgs on Dog {
        doesKnowCommand(dogCommand: SIT)
        doesKnowCommand(dogCommand: HEEL)
      }
    ", &[
        (r#"Fields "doesKnowCommand" conflict because they have differing arguments. Use different aliases on the fields to fetch both if this was intentional."#, &[(3, 9), (4, 9)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_AllowDifferentArgsWhereNoConflictIsPossible", false, "
      fragment conflictingArgs on Pet {
        ... on Dog {
          name(surname: true)
        }
        ... on Cat {
          name
        }
      }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_EncountersConflictInFragments", false, "
      {
        ...A
        ...B
      }
      fragment A on Type {
        x: a
      }
      fragment B on Type {
        x: b
      }
    ", &[
        (r#"Fields "x" conflict because a and b are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(7, 9), (10, 9)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReportsEachConflictOnce", false, "
      {
        f1 {
          ...A
          ...B
        }
        f2 {
          ...B
          ...A
        }
        f3 {
          ...A
          ...B
          x: c
        }
      }
      fragment A on Type {
        x: a
      }
      fragment B on Type {
        x: b
      }
    ", &[
        (r#"Fields "x" conflict because a and b are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(18, 9), (21, 9)]),
        (r#"Fields "x" conflict because c and a are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(14, 11), (18, 9)]),
        (r#"Fields "x" conflict because c and b are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(14, 11), (21, 9)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_DeepConflict", false, "
      {
        field {
          x: a
        },
        field {
          x: b
        }
      }
    ", &[
        (r#"Fields "field" conflict because subfields "x" conflict because a and b are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(3, 9), (4, 11), (6, 9), (7, 11)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_DeepConflictWithMultipleIssues", false, "
      {
        field {
          x: a
          y: c
        },
        field {
          x: b
          y: d
        }
      }
    ", &[
        (r#"Fields "field" conflict because subfields "x" conflict because a and b are different fields and subfields "y" conflict because c and d are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(3, 9), (4, 11), (5, 11), (7, 9), (8, 11), (9, 11)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_VeryDeepConflict", false, "
      {
        field {
          deepField {
            x: a
          }
        },
        field {
          deepField {
            x: b
          }
        }
      }
    ", &[
        (r#"Fields "field" conflict because subfields "deepField" conflict because subfields "x" conflict because a and b are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(3, 9), (4, 11), (5, 13), (8, 9), (9, 11), (10, 13)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReportsDeepConflictToNearestCommonAncestor", false, "
      {
        field {
          deepField {
            x: a
          }
          deepField {
            x: b
          }
        },
        field {
          deepField {
            y
          }
        }
      }
    ", &[
        (r#"Fields "deepField" conflict because subfields "x" conflict because a and b are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(4, 11), (5, 13), (7, 11), (8, 13)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReportsDeepConflictToNearestCommonAncestorInFragments", false, "
      {
        field {
          ...F
        }
        field {
          ...F
        }
      }
      fragment F on T {
        deepField {
          deeperField {
            x: a
          }
          deeperField {
            x: b
          }
        },
        deepField {
          deeperField {
            y
          }
        }
      }
    ", &[
        (r#"Fields "deeperField" conflict because subfields "x" conflict because a and b are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(12, 11), (13, 13), (15, 11), (16, 13)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReportsDeepConflictInNestedFragments", false, "
      {
        field {
          ...F
        }
        field {
          ...I
        }
      }
      fragment F on T {
        x: a
        ...G
      }
      fragment G on T {
        y: c
      }
      fragment I on T {
        y: d
        ...J
      }
      fragment J on T {
        x: b
      }
    ", &[
        (r#"Fields "field" conflict because subfields "x" conflict because a and b are different fields and subfields "y" conflict because c and d are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(3, 9), (11, 9), (15, 9), (6, 9), (22, 9), (18, 9)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_IgnoresUnknownFragments", false, "
    {
      field
      ...Unknown
      ...Known
    }

    fragment Known on T {
      field
      ...OtherUnknown
    }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReturnTypesMustBeUnambiguous_ConflictingReturnTypesWhichPotentiallyOverlap", true, "
        {
          someBox {
            ...on IntBox {
              scalar
            }
            ...on NonNullStringBox1 {
              scalar
            }
          }
        }
    ", &[
        (r#"Fields "scalar" conflict because they return conflicting types Int and String!. Use different aliases on the fields to fetch both if this was intentional."#, &[(5, 15), (8, 15)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReturnTypesMustBeUnambiguous_CompatibleReturnShapesOnDifferentReturnTypes", true, "
      {
        someBox {
          ... on SomeBox {
            deepBox {
              unrelatedField
            }
          }
          ... on StringBox {
            deepBox {
              unrelatedField
            }
          }
        }
      }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReturnTypesMustBeUnambiguous_DisallowsDifferingReturnTypesDespiteNoOverlap", true, "
        {
          someBox {
            ... on IntBox {
              scalar
            }
            ... on StringBox {
              scalar
            }
          }
        }
    ", &[
        (r#"Fields "scalar" conflict because they return conflicting types Int and String. Use different aliases on the fields to fetch both if this was intentional."#, &[(5, 15), (8, 15)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReturnTypesMustBeUnambiguous_ReportsCorrectlyWhenANonExclusiveFollosAnExclusive", true, "
        {
          someBox {
            ... on IntBox {
              deepBox {
                ...X
              }
            }
          }
          someBox {
            ... on StringBox {
              deepBox {
                ...Y
              }
            }
          }
          memoed: someBox {
            ... on IntBox {
              deepBox {
                ...X
              }
            }
          }
          memoed: someBox {
            ... on StringBox {
              deepBox {
                ...Y
              }
            }
          }
          other: someBox {
            ...X
          }
          other: someBox {
            ...Y
          }
        }
        fragment X on SomeBox {
          scalar
        }
        fragment Y on SomeBox {
          scalar: unrelatedField
        }
    ", &[
        (r#"Fields "other" conflict because subfields "scalar" conflict because scalar and unrelatedField are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(31, 11), (39, 11), (34, 11), (42, 11)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReturnTypesMustBeUnambiguous_DisallowsDifferingReturnTypeNullabilityDespiteNoOverlap", true, "
        {
          someBox {
            ... on NonNullStringBox1 {
              scalar
            }
            ... on StringBox {
              scalar
            }
          }
        }
    ", &[
        (r#"Fields "scalar" conflict because they return conflicting types String! and String. Use different aliases on the fields to fetch both if this was intentional."#, &[(5, 15), (8, 15)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReturnTypesMustBeUnambiguous_DisallowsDifferingReturnTypeListDespiteNoOverlap", true, "
        {
          someBox {
            ... on IntBox {
              box: listStringBox {
                scalar
              }
            }
            ... on StringBox {
              box: stringBox {
                scalar
              }
            }
          }
        }
    ", &[
        (r#"Fields "box" conflict because they return conflicting types [StringBox] and StringBox. Use different aliases on the fields to fetch both if this was intentional."#, &[(5, 15), (10, 15)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReturnTypesMustBeUnambiguous_DisallowsDifferingReturnTypeListDespiteNoOverlap", true, "
        {
          someBox {
            ... on IntBox {
              box: stringBox {
                scalar
              }
            }
            ... on StringBox {
              box: listStringBox {
                scalar
              }
            }
          }
        }
    ", &[
        (r#"Fields "box" conflict because they return conflicting types StringBox and [StringBox]. Use different aliases on the fields to fetch both if this was intentional."#, &[(5, 15), (10, 15)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReturnTypesMustBeUnambiguous_DisallowsDifferingSubfields", true, "
        {
          someBox {
            ... on IntBox {
              box: stringBox {
                val: scalar
                val: unrelatedField
              }
            }
            ... on StringBox {
              box: stringBox {
                val: scalar
              }
            }
          }
        }
    ", &[
        (r#"Fields "val" conflict because scalar and unrelatedField are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(6, 17), (7, 17)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReturnTypesMustBeUnambiguous_DisallowsDifferingDeepReturnTypesDespiteNoOverlap", true, "
        {
          someBox {
            ... on IntBox {
              box: stringBox {
                scalar
              }
            }
            ... on StringBox {
              box: intBox {
                scalar
              }
            }
          }
        }
    ", &[
        (r#"Fields "box" conflict because subfields "scalar" conflict because they return conflicting types String and Int. Use different aliases on the fields to fetch both if this was intentional."#, &[(5, 15), (6, 17), (10, 15), (11, 17)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReturnTypesMustBeUnambiguous_AllowsNonConflictingOverlappingTypes", true, "
        {
          someBox {
            ... on IntBox {
              scalar: unrelatedField
            }
            ... on StringBox {
              scalar
            }
          }
        }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReturnTypesMustBeUnambiguous_SameWrappedScalarReturnTypes", true, "
        {
          someBox {
            ...on NonNullStringBox1 {
              scalar
            }
            ...on NonNullStringBox2 {
              scalar
            }
          }
        }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReturnTypesMustBeUnambiguous_AllowsInlineTypelessFragments", true, "
        {
          a
          ... {
            a
          }
        }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReturnTypesMustBeUnambiguous_ComparesDeepTypesIncludingList", true, "
        {
          connection {
            ...edgeID
            edges {
              node {
                id: name
              }
            }
          }
        }

        fragment edgeID on Connection {
          edges {
            node {
              id
            }
          }
        }
    ", &[
        (r#"Fields "edges" conflict because subfields "node" conflict because subfields "id" conflict because name and id are different fields. Use different aliases on the fields to fetch both if this was intentional."#, &[(5, 13), (6, 15), (7, 17), (14, 11), (15, 13), (16, 15)]),
    ]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_ReturnTypesMustBeUnambiguous_IgnoresUnknownTypes", true, "
        {
          someBox {
            ...on UnknownType {
              scalar
            }
            ...on NonNullStringBox2 {
              scalar
            }
          }
        }
    ", &[]),
    (OverlappingFieldsCanBeMerged, "OverlappingFieldsCanBeMerged_NilCrash", false, "subscription {e}", &[]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_OfTheSameObject", false, "
      fragment objectWithinObject on Dog { ...dogFragment }
      fragment dogFragment on Dog { barkVolume }
    ", &[]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_OfTheSameObjectWithInlineFragment", false, "
      fragment objectWithinObjectAnon on Dog { ... on Dog { barkVolume } }
    ", &[]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_ObjectIntoAnImplementedInterface", false, "
      fragment objectWithinInterface on Pet { ...dogFragment }
      fragment dogFragment on Dog { barkVolume }
    ", &[]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_ObjectIntoContainingUnion", false, "
      fragment objectWithinUnion on CatOrDog { ...dogFragment }
      fragment dogFragment on Dog { barkVolume }
    ", &[]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_UnionIntoContainedObject", false, "
      fragment unionWithinObject on Dog { ...catOrDogFragment }
      fragment catOrDogFragment on CatOrDog { __typename }
    ", &[]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_UnionIntoOverlappingInterface", false, "
      fragment unionWithinInterface on Pet { ...catOrDogFragment }
      fragment catOrDogFragment on CatOrDog { __typename }
    ", &[]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_UnionIntoOverlappingUnion", false, "
      fragment unionWithinUnion on DogOrHuman { ...catOrDogFragment }
      fragment catOrDogFragment on CatOrDog { __typename }
    ", &[]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_InterfaceIntoImplementedObject", false, "
      fragment interfaceWithinObject on Dog { ...petFragment }
      fragment petFragment on Pet { name }
    ", &[]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_InterfaceIntoOverlappingInterface", false, "
      fragment interfaceWithinInterface on Pet { ...beingFragment }
      fragment beingFragment on Being { name }
    ", &[]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_InterfaceIntoOverlappingInterfaceInInlineFragment", false, "
      fragment interfaceWithinInterface on Pet { ... on Being { name } }
    ", &[]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_InterfaceIntoOverlappingUnion", false, "
      fragment interfaceWithinUnion on CatOrDog { ...petFragment }
      fragment petFragment on Pet { name }
    ", &[]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_DifferentObjectIntoObject", false, "
      fragment invalidObjectWithinObject on Cat { ...dogFragment }
      fragment dogFragment on Dog { barkVolume }
    ", &[
        (r#"Fragment "dogFragment" cannot be spread here as objects of type "Cat" can never be of type "Dog"."#, &[(2, 51)]),
    ]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_DifferentObjectIntoObjectInInlineFragment", false, "
      fragment invalidObjectWithinObjectAnon on Cat {
        ... on Dog { barkVolume }
      }
    ", &[
        (r#"Fragment cannot be spread here as objects of type "Cat" can never be of type "Dog"."#, &[(3, 9)]),
    ]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_ObjectIntoNotImplementingInterface", false, "
      fragment invalidObjectWithinInterface on Pet { ...humanFragment }
      fragment humanFragment on Human { pets { name } }
    ", &[
        (r#"Fragment "humanFragment" cannot be spread here as objects of type "Pet" can never be of type "Human"."#, &[(2, 54)]),
    ]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_ObjectIntoNotContainingUnion", false, "
      fragment invalidObjectWithinUnion on CatOrDog { ...humanFragment }
      fragment humanFragment on Human { pets { name } }
    ", &[
        (r#"Fragment "humanFragment" cannot be spread here as objects of type "CatOrDog" can never be of type "Human"."#, &[(2, 55)]),
    ]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_UnionIntoNotContainedObject", false, "
      fragment invalidUnionWithinObject on Human { ...catOrDogFragment }
      fragment catOrDogFragment on CatOrDog { __typename }
    ", &[
        (r#"Fragment "catOrDogFragment" cannot be spread here as objects of type "Human" can never be of type "CatOrDog"."#, &[(2, 52)]),
    ]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_UnionIntoNonOverlappingInterface", false, "
      fragment invalidUnionWithinInterface on Pet { ...humanOrAlienFragment }
      fragment humanOrAlienFragment on HumanOrAlien { __typename }
    ", &[
        (r#"Fragment "humanOrAlienFragment" cannot be spread here as objects of type "Pet" can never be of type "HumanOrAlien"."#, &[(2, 53)]),
    ]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_UnionIntoNonOverlappingUnion", false, "
      fragment invalidUnionWithinUnion on CatOrDog { ...humanOrAlienFragment }
      fragment humanOrAlienFragment on HumanOrAlien { __typename }
    ", &[
        (r#"Fragment "humanOrAlienFragment" cannot be spread here as objects of type "CatOrDog" can never be of type "HumanOrAlien"."#, &[(2, 54)]),
    ]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_InterfaceIntoNonImplementingObject", false, "
      fragment invalidInterfaceWithinObject on Cat { ...intelligentFragment }
      fragment intelligentFragment on Intelligent { iq }
    ", &[
        (r#"Fragment "intelligentFragment" cannot be spread here as objects of type "Cat" can never be of type "Intelligent"."#, &[(2, 54)]),
    ]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_InterfaceIntoNonOverlappingInterface", false, "
      fragment invalidInterfaceWithinInterface on Pet {
        ...intelligentFragment
      }
      fragment intelligentFragment on Intelligent { iq }
    ", &[
        (r#"Fragment "intelligentFragment" cannot be spread here as objects of type "Pet" can never be of type "Intelligent"."#, &[(3, 9)]),
    ]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_InterfaceIntoNonOverlappingInterfaceInInlineFragment", false, "
      fragment invalidInterfaceWithinInterfaceAnon on Pet {
        ...on Intelligent { iq }
      }
    ", &[
        (r#"Fragment cannot be spread here as objects of type "Pet" can never be of type "Intelligent"."#, &[(3, 9)]),
    ]),
    (PossibleFragmentSpreads, "PossibleFragmentSpreads_InterfaceIntoNonOverlappingUnion", false, "
      fragment invalidInterfaceWithinUnion on HumanOrAlien { ...petFragment }
      fragment petFragment on Pet { name }
    ", &[
        (r#"Fragment "petFragment" cannot be spread here as objects of type "HumanOrAlien" can never be of type "Pet"."#, &[(2, 62)]),
    ]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_IgnoresUnknownArguments", false, "
      {
        dog {
          isHousetrained(unknownArgument: true)
        }
      }
    ", &[]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_ValidNonNullableValue_ArgOnOptionalArg", false, "
        {
          dog {
            isHousetrained(atOtherHomes: true)
          }
        }
    ", &[]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_ValidNonNullableValue_NoArgOnOptionalArg", false, "
        {
          dog {
            isHousetrained
          }
        }
    ", &[]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_ValidNonNullableValue_MultipleArgs", false, "
        {
          complicatedArgs {
            multipleReqs(req1: 1, req2: 2)
          }
        }
    ", &[]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_ValidNonNullableValue_MultipleArgsReverseOrder", false, "
        {
          complicatedArgs {
            multipleReqs(req2: 2, req1: 1)
          }
        }
    ", &[]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_ValidNonNullableValue_NoArgsOnMultipleOptional", false, "
        {
          complicatedArgs {
            multipleOpts
          }
        }
    ", &[]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_ValidNonNullableValue_OneArgOnMultipleOptional", false, "
        {
          complicatedArgs {
            multipleOpts(opt1: 1)
          }
        }
    ", &[]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_ValidNonNullableValue_SecondArgOnMultipleOptional", false, "
        {
          complicatedArgs {
            multipleOpts(opt2: 1)
          }
        }
    ", &[]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_ValidNonNullableValue_MultipleReqsOnMixedList", false, "
        {
          complicatedArgs {
            multipleOptAndReq(req1: 3, req2: 4)
          }
        }
    ", &[]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_ValidNonNullableValue_MultipleReqsAndOneOptOnMixedList", false, "
        {
          complicatedArgs {
            multipleOptAndReq(req1: 3, req2: 4, opt1: 5)
          }
        }
    ", &[]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_ValidNonNullableValue_AllReqsAndOptsOnMixedList", false, "
        {
          complicatedArgs {
            multipleOptAndReq(req1: 3, req2: 4, opt1: 5, opt2: 6)
          }
        }
    ", &[]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_InvalidNonNullableValue_MissingOneNonNullableArgument", false, "
        {
          complicatedArgs {
            multipleReqs(req2: 2)
          }
        }
    ", &[
        (r#"Field "multipleReqs" argument "req1" of type "Int!" is required but not provided."#, &[(4, 13)]),
    ]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_InvalidNonNullableValue_MissingMultipleNonNullableArguments", false, "
        {
          complicatedArgs {
            multipleReqs
          }
        }
    ", &[
        (r#"Field "multipleReqs" argument "req1" of type "Int!" is required but not provided."#, &[(4, 13)]),
        (r#"Field "multipleReqs" argument "req2" of type "Int!" is required but not provided."#, &[(4, 13)]),
    ]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_InvalidNonNullableValue_IncorrectValueAndMissingArgument", false, r#"
        {
          complicatedArgs {
            multipleReqs(req1: "one")
          }
        }
    "#, &[
        (r#"Field "multipleReqs" argument "req2" of type "Int!" is required but not provided."#, &[(4, 13)]),
    ]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_DirectiveArguments_IgnoresUnknownDirectives", false, "
        {
          dog @unknown
        }
    ", &[]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_DirectiveArguments_WithDirectivesOfValidTypes", false, "
        {
          dog @include(if: true) {
            name
          }
          human @skip(if: false) {
            name
          }
        }
    ", &[]),
    (ProvidedNonNullArguments, "ProvidedNonNullArguments_DirectiveArguments_WithDirectiveWithMissingTypes", false, "
        {
          dog @include {
            name @skip
          }
        }
    ", &[
        (r#"Directive "@include" argument "if" of type "Boolean!" is required but not provided."#, &[(3, 15)]),
        (r#"Directive "@skip" argument "if" of type "Boolean!" is required but not provided."#, &[(4, 18)]),
    ]),
    (ScalarLeafs, "ScalarLeafs_ValidScalarSelection", false, "
      fragment scalarSelection on Dog {
        barks
      }
    ", &[]),
    (ScalarLeafs, "ScalarLeafs_ObjectTypeMissingSelection", false, "
      query directQueryOnObjectWithoutSubFields {
        human
      }
    ", &[
        (r#"Field "human" of type "Human" must have a sub selection."#, &[(3, 9)]),
    ]),
    (ScalarLeafs, "ScalarLeafs_InterfaceTypeMissingSelection", false, "
      {
        human { pets }
      }
    ", &[
        (r#"Field "pets" of type "[Pet]" must have a sub selection."#, &[(3, 17)]),
    ]),
    (ScalarLeafs, "ScalarLeafs_ValidScalarSelectionWithArgs", false, "
      fragment scalarSelectionWithArgs on Dog {
        doesKnowCommand(dogCommand: SIT)
      }
    ", &[]),
    (ScalarLeafs, "ScalarLeafs_ScalarSelectionNotAllowedOnBoolean", false, "
      fragment scalarSelectionsNotAllowedOnBoolean on Dog {
        barks { sinceWhen }
      }
    ", &[
        (r#"Field "barks" of type "Boolean" must not have a sub selection."#, &[(3, 15)]),
    ]),
    (ScalarLeafs, "ScalarLeafs_ScalarSelectionNotAllowedOnEnum", false, "
      fragment scalarSelectionsNotAllowedOnEnum on Cat {
        furColor { inHexdec }
      }
    ", &[
        (r#"Field "furColor" of type "FurColor" must not have a sub selection."#, &[(3, 18)]),
    ]),
    (ScalarLeafs, "ScalarLeafs_ScalarSelectionNotAllowedWithArgs", false, "
      fragment scalarSelectionsNotAllowedWithArgs on Dog {
        doesKnowCommand(dogCommand: SIT) { sinceWhen }
      }
    ", &[
        (r#"Field "doesKnowCommand" of type "Boolean" must not have a sub selection."#, &[(3, 42)]),
    ]),
    (ScalarLeafs, "ScalarLeafs_ScalarSelectionNotAllowedWithDirectives", false, "
      fragment scalarSelectionsNotAllowedWithDirectives on Dog {
        name @include(if: true) { isAlsoHumanName }
      }
    ", &[
        (r#"Field "name" of type "String" must not have a sub selection."#, &[(3, 33)]),
    ]),
    (ScalarLeafs, "ScalarLeafs_ScalarSelectionNotAllowedWithDirectivesAndArgs", false, "
      fragment scalarSelectionsNotAllowedWithDirectivesAndArgs on Dog {
        doesKnowCommand(dogCommand: SIT) @include(if: true) { sinceWhen }
      }
    ", &[
        (r#"Field "doesKnowCommand" of type "Boolean" must not have a sub selection."#, &[(3, 61)]),
    ]),
    (UniqueArgumentNames, "UniqueArgumentNames_NoArgumentsOnField", false, "
      {
        field
      }
    ", &[]),
    (UniqueArgumentNames, "UniqueArgumentNames_NoArgumentsOnDirective", false, "
      {
        field @directive
      }
    ", &[]),
    (UniqueArgumentNames, "UniqueArgumentNames_ArgumentOnField", false, r#"
      {
        field(arg: "value")
      }
    "#, &[]),
    (UniqueArgumentNames, "UniqueArgumentNames_ArgumentOnDirective", false, r#"
      {
        field @directive(arg: "value")
      }
    "#, &[]),
    (UniqueArgumentNames, "UniqueArgumentNames_SameArgumentOnTwoFields", false, r#"
      {
        one: field(arg: "value")
        two: field(arg: "value")
      }
    "#, &[]),
    (UniqueArgumentNames, "UniqueArgumentNames_SameArgumentOnFieldAndDirective", false, r#"
      {
        field(arg: "value") @directive(arg: "value")
      }
    "#, &[]),
    (UniqueArgumentNames, "UniqueArgumentNames_SameArgumentOnTwoDirectives", false, r#"
      {
        field @directive1(arg: "value") @directive2(arg: "value")
      }
    "#, &[]),
    (UniqueArgumentNames, "UniqueArgumentNames_MultipleFieldArguments", false, r#"
      {
        field(arg1: "value", arg2: "value", arg3: "value")
      }
    "#, &[]),
    (UniqueArgumentNames, "UniqueArgumentNames_MultipleDirectiveArguments", false, r#"
      {
        field @directive(arg1: "value", arg2: "value", arg3: "value")
      }
    "#, &[]),
    (UniqueArgumentNames, "UniqueArgumentNames_DuplicateFieldArguments", false, r#"
      {
        field(arg1: "value", arg1: "value")
      }
    "#, &[
        (r#"There can be only one argument named "arg1"."#, &[(3, 15), (3, 30)]),
    ]),
    (UniqueArgumentNames, "UniqueArgumentNames_ManyDuplicateFieldArguments", false, r#"
      {
        field(arg1: "value", arg1: "value", arg1: "value")
      }
    "#, &[
        (r#"There can be only one argument named "arg1"."#, &[(3, 15), (3, 30)]),
        (r#"There can be only one argument named "arg1"."#, &[(3, 15), (3, 45)]),
    ]),
    (UniqueArgumentNames, "UniqueArgumentNames_DuplicateDirectiveArguments", false, r#"
      {
        field @directive(arg1: "value", arg1: "value")
      }
    "#, &[
        (r#"There can be only one argument named "arg1"."#, &[(3, 26), (3, 41)]),
    ]),
    (UniqueArgumentNames, "UniqueArgumentNames_ManyDuplicateDirectiveArguments", false, r#"
      {
        field @directive(arg1: "value", arg1: "value", arg1: "value")
      }
    "#, &[
        (r#"There can be only one argument named "arg1"."#, &[(3, 26), (3, 41)]),
        (r#"There can be only one argument named "arg1"."#, &[(3, 26), (3, 56)]),
    ]),
    (UniqueFragmentNames, "UniqueFragmentNames_NoFragments", false, "
      {
        field
      }
    ", &[]),
    (UniqueFragmentNames, "UniqueFragmentNames_OneFragment", false, "
      {
        ...fragA
      }

      fragment fragA on Type {
        field
      }
    ", &[]),
    (UniqueFragmentNames, "UniqueFragmentNames_ManyFragments", false, "
      {
        ...fragA
        ...fragB
        ...fragC
      }
      fragment fragA on Type {
        fieldA
      }
      fragment fragB on Type {
        fieldB
      }
      fragment fragC on Type {
        fieldC
      }
    ", &[]),
    (UniqueFragmentNames, "UniqueFragmentNames_InlineFragmentsAreAlwaysUnique", false, "
      {
        ...on Type {
          fieldA
        }
        ...on Type {
          fieldB
        }
      }
    ", &[]),
    (UniqueFragmentNames, "UniqueFragmentNames_FragmentAndOperationNamedTheSame", false, "
      query Foo {
        ...Foo
      }
      fragment Foo on Type {
        field
      }
    ", &[]),
    (UniqueFragmentNames, "UniqueFragmentNames_FragmentsNamedTheSame", false, "
      {
        ...fragA
      }
      fragment fragA on Type {
        fieldA
      }
      fragment fragA on Type {
        fieldB
      }
    ", &[
        (r#"There can only be one fragment named "fragA"."#, &[(5, 16), (8, 16)]),
    ]),
    (UniqueFragmentNames, "UniqueFragmentNames_FragmentsNamedTheSameWithoutBeingReferenced", false, "
      fragment fragA on Type {
        fieldA
      }
      fragment fragA on Type {
        fieldB
      }
    ", &[
        (r#"There can only be one fragment named "fragA"."#, &[(2, 16), (5, 16)]),
    ]),
    (UniqueInputFieldNames, "UniqueInputFieldNames_InputObjectWithFields", false, "
      {
        field(arg: { f: true })
      }
    ", &[]),
    (UniqueInputFieldNames, "UniqueInputFieldNames_SameInputObjectWithinTwoArgs", false, "
      {
        field(arg1: { f: true }, arg2: { f: true })
      }
    ", &[]),
    (UniqueInputFieldNames, "UniqueInputFieldNames_MultipleInputObjectFields", false, r#"
      {
        field(arg: { f1: "value", f2: "value", f3: "value" })
      }
    "#, &[]),
    (UniqueInputFieldNames, "UniqueInputFieldNames_AllowsForNestedInputObjectsWithSimilarFields", false, "
      {
        field(arg: {
          deep: {
            deep: {
              id: 1
            }
            id: 1
          }
          id: 1
        })
      }
    ", &[]),
    (UniqueInputFieldNames, "UniqueInputFieldNames_DuplicateInputObjectFields", false, r#"
      {
        field(arg: { f1: "value", f1: "value" })
      }
    "#, &[
        (r#"There can be only one input field named "f1"."#, &[(3, 22), (3, 35)]),
    ]),
    (UniqueInputFieldNames, "UniqueInputFieldNames_ManyDuplicateInputObjectFields", false, r#"
      {
        field(arg: { f1: "value", f1: "value", f1: "value" })
      }
    "#, &[
        (r#"There can be only one input field named "f1"."#, &[(3, 22), (3, 35)]),
        (r#"There can be only one input field named "f1"."#, &[(3, 22), (3, 48)]),
    ]),
    (UniqueOperationNames, "UniqueOperationNames_NoOperations", false, "
      fragment fragA on Type {
        field
      }
    ", &[]),
    (UniqueOperationNames, "UniqueOperationNames_OneAnonOperation", false, "
      {
        field
      }
    ", &[]),
    (UniqueOperationNames, "UniqueOperationNames_OneNamedOperation", false, "
      query Foo {
        field
      }
    ", &[]),
    (UniqueOperationNames, "UniqueOperationNames_MultipleOperations", false, "
      query Foo {
        field
      }

      query Bar {
        field
      }
    ", &[]),
    (UniqueOperationNames, "UniqueOperationNames_MultipleOperationsOfDifferentTypes", false, "
      query Foo {
        field
      }

      mutation Bar {
        field
      }

      subscription Baz {
      	field
      }
    ", &[]),
    (UniqueOperationNames, "UniqueOperationNames_FragmentAndOperationNamedTheSame", false, "
      query Foo {
        ...Foo
      }
      fragment Foo on Type {
        field
      }
    ", &[]),
    (UniqueOperationNames, "UniqueOperationNames_MultipleOperationsOfSameName", false, "
      query Foo {
        fieldA
      }
      query Foo {
        fieldB
      }
    ", &[
        (r#"There can only be one operation named "Foo"."#, &[(2, 13), (5, 13)]),
    ]),
    (UniqueOperationNames, "UniqueOperationNames_MultipleOperationsOfSameNameOfDifferentTypes_Mutation", false, "
      query Foo {
        fieldA
      }
      mutation Foo {
        fieldB
      }
    ", &[
        (r#"There can only be one operation named "Foo"."#, &[(2, 13), (5, 16)]),
    ]),
    (UniqueOperationNames, "UniqueOperationNames_MultipleOperationsOfSameNameOfDifferentTypes_Subscription", false, "
      query Foo {
        fieldA
      }
      subscription Foo {
        fieldB
      }
    ", &[
        (r#"There can only be one operation named "Foo"."#, &[(2, 13), (5, 20)]),
    ]),
    (UniqueOperationNames, "UniqueOperationNames_MultipleAnonymousOperations", false, "{a}{b}", &[
        (r#"There can only be one operation named ""."#, &[(1, 1), (1, 4)]),
    ]),
    (UniqueVariableNames, "UniqueVariableNames_UniqueVariableNames", false, "
      query A($x: Int, $y: String) { __typename }
      query B($x: String, $y: Int) { __typename }
    ", &[]),
    (UniqueVariableNames, "UniqueVariableNames_DuplicateVariableNames", false, "
      query A($x: Int, $x: Int, $x: String) { __typename }
      query B($x: String, $x: Int) { __typename }
      query C($x: Int, $x: Int) { __typename }
    ", &[
        (r#"There can only be one variable named "x"."#, &[(2, 16), (2, 25)]),
        (r#"There can only be one variable named "x"."#, &[(2, 16), (2, 34)]),
        (r#"There can only be one variable named "x"."#, &[(3, 16), (3, 28)]),
        (r#"There can only be one variable named "x"."#, &[(4, 16), (4, 25)]),
    ]),
    (VariablesAreInputTypes, "VariablesAreInputTypes_", false, "
      query Foo($a: String, $b: [Boolean!]!, $c: ComplexInput) {
        field(a: $a, b: $b, c: $c)
      }
    ", &[]),
    (VariablesAreInputTypes, "VariablesAreInputTypes_1", false, "
      query Foo($a: Dog, $b: [[CatOrDog!]]!, $c: Pet) {
        field(a: $a, b: $b, c: $c)
      }
    ", &[
        (r#"Variable "$a" cannot be non-input type "Dog"."#, &[(2, 21)]),
        (r#"Variable "$b" cannot be non-input type "[[CatOrDog!]]!"."#, &[(2, 30)]),
        (r#"Variable "$c" cannot be non-input type "Pet"."#, &[(2, 50)]),
    ]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_BooleanToBoolean", false, "
      query Query($booleanArg: Boolean)
      {
        complicatedArgs {
          booleanArgField(booleanArg: $booleanArg)
        }
      }
    ", &[]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_BooleanToBooleanWithinFragment", false, "
      fragment booleanArgFrag on ComplicatedArgs {
        booleanArgField(booleanArg: $booleanArg)
      }
      query Query($booleanArg: Boolean)
      {
        complicatedArgs {
          ...booleanArgFrag
        }
      }
    ", &[]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_BooleanToBooleanWithinFragment", false, "
      query Query($booleanArg: Boolean)
      {
        complicatedArgs {
          ...booleanArgFrag
        }
      }
      fragment booleanArgFrag on ComplicatedArgs {
        booleanArgField(booleanArg: $booleanArg)
      }
    ", &[]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_NonNullableBooleanToBoolean", false, "
      query Query($nonNullBooleanArg: Boolean!)
      {
        complicatedArgs {
          booleanArgField(booleanArg: $nonNullBooleanArg)
        }
      }
    ", &[]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_NonNullableBooleanToBooleanWithinFragment", false, "
      fragment booleanArgFrag on ComplicatedArgs {
        booleanArgField(booleanArg: $nonNullBooleanArg)
      }

      query Query($nonNullBooleanArg: Boolean!)
      {
        complicatedArgs {
          ...booleanArgFrag
        }
      }
    ", &[]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_IntToNonNullableIntWithDefault", false, "
      query Query($intArg: Int = 1)
      {
        complicatedArgs {
          nonNullIntArgField(nonNullIntArg: $intArg)
        }
      }
    ", &[]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_ListOfStringToListOfString", false, "
      query Query($stringListVar: [String])
      {
        complicatedArgs {
          stringListArgField(stringListArg: $stringListVar)
        }
      }
    ", &[]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_ListOfNonNullableStringToListOfString", false, "
      query Query($stringListVar: [String!])
      {
        complicatedArgs {
          stringListArgField(stringListArg: $stringListVar)
        }
      }
    ", &[]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_StringToListOfStringInItemPosition", false, "
      query Query($stringVar: String)
      {
        complicatedArgs {
          stringListArgField(stringListArg: [$stringVar])
        }
      }
    ", &[]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_NonNullableStringToListOfStringInItemPosition", false, "
      query Query($stringVar: String!)
      {
        complicatedArgs {
          stringListArgField(stringListArg: [$stringVar])
        }
      }
    ", &[]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_ComplexInputToComplexInput", false, "
      query Query($complexVar: ComplexInput)
      {
        complicatedArgs {
          complexArgField(complexArg: $complexVar)
        }
      }
    ", &[]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_ComplexInputToComplexInputInFieldPosition", false, "
      query Query($boolVar: Boolean = false)
      {
        complicatedArgs {
          complexArgField(complexArg: {requiredArg: $boolVar})
        }
      }
    ", &[]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_NonNullableBooleanToNonNullableBooleanInDirective", false, "
      query Query($boolVar: Boolean!)
      {
        dog @include(if: $boolVar)
      }
    ", &[]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_NonNullableBooleanToNonNullableBooleanInDirectiveInDirectiveWithDefault", false, "
      query Query($boolVar: Boolean = false)
      {
        dog @include(if: $boolVar)
      }
    ", &[]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_IntToNonNullableInt", false, "
      query Query($intArg: Int) {
        complicatedArgs {
          nonNullIntArgField(nonNullIntArg: $intArg)
        }
      }
    ", &[
        (r#"Variable "$intArg" of type "Int" used in position expecting type "Int!"."#, &[(2, 19), (4, 45)]),
    ]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_IntToNonNullableIntWithinFragment", false, "
      fragment nonNullIntArgFieldFrag on ComplicatedArgs {
        nonNullIntArgField(nonNullIntArg: $intArg)
      }

      query Query($intArg: Int) {
        complicatedArgs {
          ...nonNullIntArgFieldFrag
        }
      }
    ", &[
        (r#"Variable "$intArg" of type "Int" used in position expecting type "Int!"."#, &[(6, 19), (3, 43)]),
    ]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_IntToNonNullableIntWithinNestedFragment", false, "
      fragment outerFrag on ComplicatedArgs {
        ...nonNullIntArgFieldFrag
      }

      fragment nonNullIntArgFieldFrag on ComplicatedArgs {
        nonNullIntArgField(nonNullIntArg: $intArg)
      }

      query Query($intArg: Int) {
        complicatedArgs {
          ...outerFrag
        }
      }
    ", &[
        (r#"Variable "$intArg" of type "Int" used in position expecting type "Int!"."#, &[(10, 19), (7, 43)]),
    ]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_StringOverBoolean", false, "
      query Query($stringVar: String) {
        complicatedArgs {
          booleanArgField(booleanArg: $stringVar)
        }
      }
    ", &[
        (r#"Variable "$stringVar" of type "String" used in position expecting type "Boolean"."#, &[(2, 19), (4, 39)]),
    ]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_StringToListOfString", false, "
      query Query($stringVar: String) {
        complicatedArgs {
          stringListArgField(stringListArg: $stringVar)
        }
      }
    ", &[
        (r#"Variable "$stringVar" of type "String" used in position expecting type "[String]"."#, &[(2, 19), (4, 45)]),
    ]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_BooleanToNonNullableBooleanInDirective", false, "
      query Query($boolVar: Boolean) {
        dog @include(if: $boolVar)
      }
    ", &[
        (r#"Variable "$boolVar" of type "Boolean" used in position expecting type "Boolean!"."#, &[(2, 19), (3, 26)]),
    ]),
    (VariablesInAllowedPosition, "VariablesInAllowedPosition_StringToNonNullableBooleanInDirective", false, "
      query Query($stringVar: String) {
        dog @include(if: $stringVar)
      }
    ", &[
        (r#"Variable "$stringVar" of type "String" used in position expecting type "Boolean!"."#, &[(2, 19), (3, 26)]),
    ]),
];
