use std::sync::OnceLock;

struct Tables {
    nonprintable: Vec<(u32, u32)>,
    decimal_zeroes: Vec<u32>,
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        // This sidecar is produced by the reference CPython 3.13 / Unicode
        // 15.1 oracle, retaining its actual runtime and source identities.
        let table: serde_json::Value = serde_json::from_str(include_str!("unicode15_1.json"))
            .expect("checked-in CPython Unicode table is valid JSON");
        assert_eq!(table["schema"], "io.tobkiri.python-unicode-compat.v1");
        assert_eq!(table["unicode_version"], "15.1.0");
        Tables {
            nonprintable: table["isprintable_false_ranges_inclusive"]
                .as_array()
                .expect("Unicode range list")
                .iter()
                .map(|range| {
                    let range = range.as_array().expect("inclusive Unicode range");
                    (
                        range[0].as_u64().expect("range start") as u32,
                        range[1].as_u64().expect("range end") as u32,
                    )
                })
                .collect(),
            decimal_zeroes: table["decimal_zero_codepoints"]
                .as_array()
                .expect("Unicode scalar list")
                .iter()
                .map(|value| value.as_u64().expect("Unicode scalar") as u32)
                .collect(),
        }
    })
}

pub(crate) fn is_printable(character: char) -> bool {
    let scalar = character as u32;
    let ranges = &tables().nonprintable;
    let insertion = ranges.partition_point(|(start, _)| *start <= scalar);
    insertion == 0 || scalar > ranges[insertion - 1].1
}

pub(crate) fn is_space(character: char) -> bool {
    matches!(
        character as u32,
        0x0009..=0x000d
            | 0x001c..=0x0020
            | 0x0085
            | 0x00a0
            | 0x1680
            | 0x2000..=0x200a
            | 0x2028..=0x2029
            | 0x202f
            | 0x205f
            | 0x3000
    )
}

pub(crate) fn decimal(character: char) -> Option<u8> {
    let scalar = character as u32;
    let zeroes = &tables().decimal_zeroes;
    let insertion = zeroes.partition_point(|zero| *zero <= scalar);
    if insertion == 0 {
        return None;
    }
    let value = scalar - zeroes[insertion - 1];
    (value < 10).then_some(value as u8)
}

#[cfg(test)]
mod tests {
    use super::is_space;

    #[test]
    fn whitespace_predicate_matches_frozen_cpython_313_unicode_151_table() {
        let table: serde_json::Value =
            serde_json::from_str(include_str!("unicode15_1.json")).unwrap();
        let whitespace = table["isspace_codepoints"]
            .as_array()
            .expect("frozen whitespace code points");
        let expected = whitespace
            .iter()
            .map(|value| value.as_u64().expect("Unicode scalar") as u32)
            .collect::<Vec<_>>();

        for scalar in 0..=0x10ffff {
            if let Some(character) = char::from_u32(scalar) {
                assert_eq!(
                    is_space(character),
                    expected.binary_search(&scalar).is_ok(),
                    "whitespace classification differs at U+{scalar:04X}"
                );
            }
        }
    }
}
