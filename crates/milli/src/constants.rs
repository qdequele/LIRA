pub const VERSION_MAJOR: u32 = parse_u32(env!("CARGO_PKG_VERSION_MAJOR"));
pub const VERSION_MINOR: u32 = parse_u32(env!("CARGO_PKG_VERSION_MINOR"));
pub const VERSION_PATCH: u32 = parse_u32(env!("CARGO_PKG_VERSION_PATCH"));

const fn parse_u32(s: &str) -> u32 {
    match u32::from_str_radix(s, 10) {
        Ok(version) => version,
        Err(_) => panic!("could not parse as u32"),
    }
}

pub const RESERVED_VECTORS_FIELD_NAME: &str = "_vectors";
pub const RESERVED_GEOJSON_FIELD_NAME: &str = "_geojson";

pub const RESERVED_GEO_FIELD_NAME: &str = "_geo";
pub const RESERVED_GEO_LAT_FIELD_NAME: &str = "_geo.lat";
pub const RESERVED_GEO_LNG_FIELD_NAME: &str = "_geo.lng";

/// The name of the data file of an environment (index, tasks or auth).
///
/// ZeroDB names it `zerodb.dat`, where LMDB named it `data.mdb`. Snapshots
/// and compaction name the file, so they use this constant.
pub const DATA_FILE_NAME: &str = crate::zerodb_typed::DATA_FILE_NAME;

/// The name of the temporary compacted copy of [`DATA_FILE_NAME`].
pub const DATA_FILE_COPY_NAME: &str = "zerodb.dat.cpy";

#[cfg(test)]
mod data_file_name_tests {
    #[test]
    fn copy_name_extends_data_file_name() {
        assert_eq!(super::DATA_FILE_COPY_NAME, format!("{}.cpy", super::DATA_FILE_NAME));
    }
}
