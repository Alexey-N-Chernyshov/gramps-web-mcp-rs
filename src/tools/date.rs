// Copyright 2026 Alexey Chernyshov
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! The date input shared by the create tools, and its conversion to the structure Gramps
//! stores (`gramps.gen.lib.Date`): `dateval` holds `[day, month, year, slash]` for a single
//! date and eight values (start then end) for a range or span; `modifier`, `quality` and
//! `calendar` are numbers; `text` is only displayed when `modifier` is text-only. `sortval`
//! is computed by Gramps Web itself and never sent.

use schemars::JsonSchema;
use serde::Deserialize;

use crate::{
    client::{Error, Result},
    models::GrampsDate,
};

/// `Date.MOD_TEXTONLY`: without it Gramps keeps `text` but never displays it.
const MOD_TEXTONLY: i32 = 6;

#[derive(Deserialize, JsonSchema, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum DateModifier {
    Before,
    After,
    About,
    Range,
    Span,
    From,
    To,
}

impl DateModifier {
    /// The `Date.MOD_*` constant.
    fn code(self) -> i32 {
        match self {
            Self::Before => 1,
            Self::After => 2,
            Self::About => 3,
            Self::Range => 4,
            Self::Span => 5,
            Self::From => 7,
            Self::To => 8,
        }
    }

    /// Range and span hold two dates, so eight values in `dateval`.
    fn is_compound(self) -> bool {
        matches!(self, Self::Range | Self::Span)
    }
}

#[derive(Deserialize, JsonSchema, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum DateQuality {
    Estimated,
    Calculated,
}

impl DateQuality {
    /// The `Date.QUAL_*` constant.
    fn code(self) -> i32 {
        match self {
            Self::Estimated => 1,
            Self::Calculated => 2,
        }
    }
}

#[derive(Deserialize, JsonSchema, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum Calendar {
    #[default]
    Gregorian,
    Julian,
    FrenchRepublican,
}

impl Calendar {
    /// The `Date.CAL_*` constant.
    fn code(self) -> i32 {
        match self {
            Self::Gregorian => 0,
            Self::Julian => 1,
            Self::FrenchRepublican => 3,
        }
    }

    /// Longest possible length of each month. Leap years are not checked: 29 February (and
    /// a sixth complementary day) is accepted whatever the year.
    fn max_day(self, month: i32) -> i32 {
        match self {
            // Twelve months of 30 days, then five or six complementary days as month 13.
            Self::FrenchRepublican => {
                if month == 13 {
                    6
                } else {
                    30
                }
            }
            Self::Gregorian | Self::Julian => match month {
                2 => 29,
                4 | 6 | 9 | 11 => 30,
                _ => 31,
            },
        }
    }

    fn max_month(self) -> i32 {
        match self {
            Self::FrenchRepublican => 13,
            Self::Gregorian | Self::Julian => 12,
        }
    }
}

// Plain comments on these two types, not doc comments: schemars would publish them to the
// model as schema descriptions.
//
// A date with its qualifiers. Unknown fields are refused rather than ignored: a misspelt
// `calendar` or `modifier` would otherwise store a different date without a word.
#[derive(Deserialize, JsonSchema, Clone, Debug, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[schemars(inline)]
pub struct DateSpec {
    pub day: Option<i32>,
    pub month: Option<i32>,
    pub year: Option<i32>,
    pub modifier: Option<DateModifier>,
    pub quality: Option<DateQuality>,
    pub calendar: Option<Calendar>,
    pub end_day: Option<i32>,
    pub end_month: Option<i32>,
    pub end_year: Option<i32>,
    /// Free text, instead of all the other fields
    pub text: Option<String>,
}

// What a create tool accepts as `date`: the original `[day, month, year]` triple, or a
// `DateSpec` for everything the triple cannot say.
#[derive(JsonSchema, Clone, Debug, PartialEq, Eq)]
#[schemars(untagged, inline, transform = argument)]
pub enum DateParam {
    Triple([i32; 3]),
    Full(DateSpec),
}

/// Trims the published schema of what the model does not need to be told, since every
/// character of it is sent in each conversation: integer widths, `null` as an alternative
/// to leaving an optional field out (still accepted when sent), and the ban on unknown
/// fields (still enforced, with a message naming the field).
pub(crate) fn compact(schema: &mut schemars::Schema) {
    if let Some(object) = schema.as_object_mut() {
        object.remove("format");
        object.remove("additionalProperties");
        if let Some(types) = object.get_mut("type") {
            if let serde_json::Value::Array(list) = types {
                list.retain(|t| t != "null");
                if let [only] = list.as_slice() {
                    *types = only.clone();
                }
            }
        }
        if let Some(serde_json::Value::Array(values)) = object.get_mut("enum") {
            values.retain(|v| !v.is_null());
        }
    }
    schemars::transform::transform_subschemas(&mut compact, schema);
}

// The schema published for the `date` argument, which is always optional. `null` stays valid
// there, as it was when the argument only took the triple: the array branch carries it, and
// so remains the schema `date` had before the object form existed, integer width aside.
fn argument(schema: &mut schemars::Schema) {
    compact(schema);
    let triple = schema
        .as_object_mut()
        .and_then(|object| object.get_mut("anyOf"))
        .and_then(|branches| branches.get_mut(0))
        .and_then(|branch| branch.as_object_mut());
    if let Some(triple) = triple {
        triple.insert("type".into(), serde_json::json!(["array", "null"]));
    }
}

// Hand-written so that a malformed date reports what is wrong with it ("unknown variant
// `circa`, expected one of ...") instead of serde's "did not match any variant of untagged
// enum".
impl<'de> Deserialize<'de> for DateParam {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = DateParam;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                write!(
                    f,
                    "[day, month, year] or an object such as {{\"year\": 1850, \"modifier\": \"about\"}}"
                )
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                seq: A,
            ) -> std::result::Result<DateParam, A::Error> {
                Deserialize::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))
                    .map(DateParam::Triple)
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<DateParam, A::Error> {
                Deserialize::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(DateParam::Full)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

impl From<[i32; 3]> for DateSpec {
    fn from([day, month, year]: [i32; 3]) -> Self {
        Self {
            day: Some(day),
            month: Some(month),
            year: Some(year),
            ..Default::default()
        }
    }
}

/// Converts a create tool's `date` (and `create_event`'s older `date_text`, used only when
/// `date` is absent) to a Gramps date. `Ok(None)` means no date: nothing given, or the empty
/// `[0, 0, 0]` triple, which older callers may send for "unknown".
pub fn resolve(date: Option<DateParam>, date_text: Option<String>) -> Result<Option<GrampsDate>> {
    match date {
        Some(DateParam::Triple([0, 0, 0])) => Ok(None),
        Some(DateParam::Triple(triple)) => build(&triple.into()).map(Some),
        Some(DateParam::Full(spec)) => build(&spec).map(Some),
        None => Ok(date_text
            .filter(|text| !text.trim().is_empty())
            .map(text_only)),
    }
}

/// Validates `spec` and builds the Gramps date, with exactly the number of `dateval` values
/// its modifier calls for: Gramps Web answers 400 to a range holding four values, and takes a
/// single date holding eight without complaint.
pub fn build(spec: &DateSpec) -> Result<GrampsDate> {
    let start = (
        spec.day.unwrap_or(0),
        spec.month.unwrap_or(0),
        spec.year.unwrap_or(0),
    );
    let end = (
        spec.end_day.unwrap_or(0),
        spec.end_month.unwrap_or(0),
        spec.end_year.unwrap_or(0),
    );

    if let Some(text) = spec.text.as_deref().filter(|t| !t.trim().is_empty()) {
        if start != (0, 0, 0)
            || end != (0, 0, 0)
            || spec.modifier.is_some()
            || spec.quality.is_some()
            || spec.calendar.is_some()
        {
            return Err(invalid(
                "`text` makes a text-only date and cannot be combined with the other date \
                 fields: send either `text` or the structured fields",
            ));
        }
        return Ok(text_only(text.to_string()));
    }

    let calendar = spec.calendar.unwrap_or_default();
    check_part("date", start, calendar)?;
    if start == (0, 0, 0) {
        return Err(invalid(
            "the date is empty: give at least `year`, or `text` for a date that fits no \
             structure",
        ));
    }

    let compound = spec.modifier.is_some_and(DateModifier::is_compound);
    let dateval = if compound {
        check_part("end date", end, calendar)?;
        if end == (0, 0, 0) {
            return Err(invalid(
                "modifier `range` (between ... and ...) and `span` (from ... to ...) need a \
                 second date: give at least `end_year`",
            ));
        }
        if start.2 != 0 && end.2 != 0 && end.2 < start.2 {
            return Err(invalid(format!(
                "`end_year` {} is before `year` {}",
                end.2, start.2
            )));
        }
        serde_json::json!([start.0, start.1, start.2, false, end.0, end.1, end.2, false])
    } else {
        if end != (0, 0, 0) {
            return Err(invalid(
                "`end_day`/`end_month`/`end_year` are only for modifier `range` or `span`",
            ));
        }
        serde_json::json!([start.0, start.1, start.2, false])
    };

    Ok(GrampsDate {
        dateval: Some(dateval),
        modifier: spec.modifier.map(|m| serde_json::json!(m.code())),
        quality: spec.quality.map(|q| serde_json::json!(q.code())),
        // Left out for Gregorian, the default Gramps fills in.
        calendar: spec
            .calendar
            .filter(|c| *c != Calendar::Gregorian)
            .map(Calendar::code),
        ..Default::default()
    })
}

fn text_only(text: String) -> GrampsDate {
    GrampsDate {
        modifier: Some(serde_json::json!(MOD_TEXTONLY)),
        text: Some(text),
        ..Default::default()
    }
}

// The year is not bounded: Gramps is not either, and shows a negative one as B.C.E.
fn check_part(label: &str, (day, month, _): (i32, i32, i32), calendar: Calendar) -> Result<()> {
    if !(0..=calendar.max_month()).contains(&month) {
        return Err(invalid(format!(
            "{label}: month {month} is out of range (1 to {}, or 0 for unknown)",
            calendar.max_month()
        )));
    }
    if day != 0 && month == 0 {
        return Err(invalid(format!(
            "{label}: day {day} is given without a month"
        )));
    }
    if !(0..=calendar.max_day(month)).contains(&day) {
        return Err(invalid(format!(
            "{label}: day {day} is out of range for month {month} (1 to {}, or 0 for unknown)",
            calendar.max_day(month)
        )));
    }
    Ok(())
}

/// An input refused before any request. Says so, as a create is otherwise hard to tell
/// from one that failed halfway.
pub(crate) fn invalid(message: impl Into<String>) -> Error {
    Error::Validation(format!("{}. Nothing was created.", message.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(value: serde_json::Value) -> DateSpec {
        serde_json::from_value(value).unwrap()
    }

    fn built(value: serde_json::Value) -> serde_json::Value {
        serde_json::to_value(build(&spec(value)).unwrap()).unwrap()
    }

    fn error(value: serde_json::Value) -> String {
        build(&spec(value)).unwrap_err().to_string()
    }

    #[test]
    fn simple_date_has_four_values_and_nothing_else() {
        assert_eq!(
            built(json!({"day": 7, "month": 11, "year": 1867})),
            json!({"dateval": [7, 11, 1867, false]})
        );
    }

    #[test]
    fn about_estimated_sets_modifier_and_quality() {
        assert_eq!(
            built(json!({"year": 1850, "modifier": "about", "quality": "estimated"})),
            json!({"dateval": [0, 0, 1850, false], "modifier": 3, "quality": 1})
        );
    }

    #[test]
    fn modifiers_map_to_gramps_constants() {
        for (name, code) in [
            ("before", 1),
            ("after", 2),
            ("about", 3),
            ("from", 7),
            ("to", 8),
        ] {
            assert_eq!(
                built(json!({"year": 1850, "modifier": name}))["modifier"],
                json!(code),
                "modifier {name}"
            );
        }
        assert_eq!(
            built(json!({"year": 1850, "quality": "calculated"}))["quality"],
            json!(2)
        );
    }

    #[test]
    fn range_and_span_have_eight_values() {
        assert_eq!(
            built(json!({"year": 1848, "modifier": "range", "end_year": 1852})),
            json!({"dateval": [0, 0, 1848, false, 0, 0, 1852, false], "modifier": 4})
        );
        assert_eq!(
            built(json!({
                "day": 1, "month": 2, "year": 1848, "modifier": "span",
                "end_day": 3, "end_month": 4, "end_year": 1852,
            })),
            json!({"dateval": [1, 2, 1848, false, 3, 4, 1852, false], "modifier": 5})
        );
    }

    #[test]
    fn range_without_end_is_refused() {
        let msg = error(json!({"year": 1848, "modifier": "range"}));
        assert!(msg.contains("end_year"), "got: {msg}");
        assert!(msg.contains("Nothing was created"), "got: {msg}");
    }

    #[test]
    fn end_without_range_is_refused() {
        let msg = error(json!({"year": 1848, "end_year": 1852}));
        assert!(msg.contains("only for modifier"), "got: {msg}");
        let msg = error(json!({"year": 1848, "modifier": "about", "end_year": 1852}));
        assert!(msg.contains("only for modifier"), "got: {msg}");
    }

    #[test]
    fn end_before_start_is_refused() {
        let msg = error(json!({"year": 1852, "modifier": "range", "end_year": 1848}));
        assert!(msg.contains("is before"), "got: {msg}");
    }

    #[test]
    fn calendars_map_to_gramps_constants() {
        assert_eq!(
            built(json!({"day": 1, "month": 2, "year": 1700, "calendar": "julian"})),
            json!({"dateval": [1, 2, 1700, false], "calendar": 1})
        );
        assert_eq!(
            built(json!({"day": 18, "month": 2, "year": 8, "calendar": "french_republican"})),
            json!({"dateval": [18, 2, 8, false], "calendar": 3})
        );
        assert_eq!(
            built(json!({"year": 1850, "calendar": "gregorian"})),
            json!({"dateval": [0, 0, 1850, false]})
        );
    }

    #[test]
    fn french_republican_has_thirteen_months_of_thirty_days() {
        // A complementary day: month 13, up to six days.
        built(json!({"day": 6, "month": 13, "year": 3, "calendar": "french_republican"}));
        let msg = error(json!({"day": 7, "month": 13, "year": 3, "calendar": "french_republican"}));
        assert!(msg.contains("day 7"), "got: {msg}");
        let msg = error(json!({"day": 31, "month": 1, "year": 3, "calendar": "french_republican"}));
        assert!(msg.contains("day 31"), "got: {msg}");
        let msg = error(json!({"month": 13, "year": 1850}));
        assert!(msg.contains("month 13"), "got: {msg}");
    }

    #[test]
    fn impossible_parts_are_refused() {
        for (value, needle) in [
            (json!({"day": 31, "month": 4, "year": 1850}), "day 31"),
            (json!({"day": 30, "month": 2, "year": 1850}), "day 30"),
            (json!({"day": -1, "month": 2, "year": 1850}), "day -1"),
            (json!({"month": 14, "year": 1850}), "month 14"),
            (json!({"day": 7, "year": 1850}), "without a month"),
            (
                json!({"year": 1848, "modifier": "range", "end_month": 14, "end_year": 1852}),
                "end date: month 14",
            ),
        ] {
            let msg = error(value.clone());
            assert!(msg.contains(needle), "{value}: got: {msg}");
        }
        // 29 February is accepted whatever the year: leap years are not checked.
        built(json!({"day": 29, "month": 2, "year": 1900}));
        // So is any year, as in Gramps: a negative one is before the common era.
        assert_eq!(
            built(json!({"year": -12000})),
            json!({"dateval": [0, 0, -12000, false]})
        );
    }

    #[test]
    fn empty_date_is_refused() {
        let msg = error(json!({}));
        assert!(msg.contains("empty"), "got: {msg}");
        let msg = error(json!({"modifier": "about"}));
        assert!(msg.contains("empty"), "got: {msg}");
    }

    #[test]
    fn text_makes_a_text_only_date() {
        assert_eq!(
            built(json!({"text": "the Tuesday after Easter 1850"})),
            json!({"modifier": 6, "text": "the Tuesday after Easter 1850"})
        );
    }

    #[test]
    fn text_cannot_be_combined_with_structured_fields() {
        for value in [
            json!({"text": "circa 1850", "year": 1850}),
            json!({"text": "circa 1850", "modifier": "about"}),
            json!({"text": "circa 1850", "calendar": "julian"}),
        ] {
            let msg = error(value.clone());
            assert!(msg.contains("text-only"), "{value}: got: {msg}");
        }
    }

    #[test]
    fn unknown_field_and_unknown_value_are_refused_with_the_valid_ones() {
        let msg = serde_json::from_value::<DateParam>(json!({"year": 1850, "calender": "julian"}))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("calender"), "got: {msg}");
        assert!(msg.contains("calendar"), "got: {msg}");

        let msg = serde_json::from_value::<DateParam>(json!({"year": 1850, "modifier": "circa"}))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("circa"), "got: {msg}");
        assert!(msg.contains("about"), "got: {msg}");
    }

    #[test]
    fn param_accepts_the_triple_and_the_object() {
        assert_eq!(
            serde_json::from_value::<DateParam>(json!([7, 11, 1867])).unwrap(),
            DateParam::Triple([7, 11, 1867])
        );
        assert_eq!(
            serde_json::from_value::<DateParam>(json!({"year": 1850})).unwrap(),
            DateParam::Full(DateSpec {
                year: Some(1850),
                ..Default::default()
            })
        );
        assert!(serde_json::from_value::<DateParam>(json!([7, 11])).is_err());
        assert!(serde_json::from_value::<DateParam>(json!("1850")).is_err());
    }

    #[test]
    fn published_schema_is_the_triple_or_null_or_the_object() {
        let schema = serde_json::to_value(schemars::schema_for!(DateParam)).unwrap();
        // What `date` published before the object form, so that a client validating its
        // calls against the schema still sends the triple, or `null` for no date.
        assert_eq!(
            schema["anyOf"][0],
            json!({
                "type": ["array", "null"],
                "items": {"type": "integer"},
                "minItems": 3,
                "maxItems": 3,
            })
        );
        assert_eq!(schema["anyOf"][1]["type"], json!("object"));
        assert_eq!(schema["anyOf"].as_array().map(Vec::len), Some(2));
    }

    #[test]
    fn resolve_keeps_the_triple_and_date_text_working() {
        let date = resolve(Some(DateParam::Triple([7, 11, 1867])), None)
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(date).unwrap(),
            json!({"dateval": [7, 11, 1867, false]})
        );

        // `date` wins over `date_text`, as before.
        let date = resolve(
            Some(DateParam::Triple([0, 0, 1867])),
            Some("circa 1850".into()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            serde_json::to_value(date).unwrap(),
            json!({"dateval": [0, 0, 1867, false]})
        );

        let date = resolve(None, Some("circa 1850".into())).unwrap().unwrap();
        assert_eq!(
            serde_json::to_value(date).unwrap(),
            json!({"modifier": 6, "text": "circa 1850"})
        );

        assert!(resolve(None, None).unwrap().is_none());
        assert!(resolve(None, Some("  ".into())).unwrap().is_none());
        assert!(resolve(Some(DateParam::Triple([0, 0, 0])), None)
            .unwrap()
            .is_none());
    }
}
