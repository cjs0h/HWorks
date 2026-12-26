//! A `ColumnType` of sea_orm as the code that names it, without `ColumnType::`: what an entity says
//! in `column_type`, such as `Decimal(Some((16, 4)))`. How a migration makes such a column, and
//! which database has none.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Engine {
    Sqlite,
    Postgres,
    Mysql,
}

impl Engine {
    pub const ALL: [Self; 3] = [Self::Sqlite, Self::Postgres, Self::Mysql];

    /// The feature of hworks that turns it on.
    pub fn feature(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
            Self::Mysql => "mysql",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Sqlite => "SQLite",
            Self::Postgres => "PostgreSQL",
            Self::Mysql => "MySQL",
        }
    }
}

// The types without parameters, and the function of `sea_orm_migration::schema` for each.
const PLAIN: &[(&str, &str)] = &[
    ("BigInteger", "big_integer"),
    ("BigUnsigned", "big_unsigned"),
    ("Blob", "blob"),
    ("Boolean", "boolean"),
    ("Char(None)", "char"),
    ("Date", "date"),
    ("DateTime", "date_time"),
    ("Decimal(None)", "decimal"),
    ("Double", "double"),
    ("Float", "float"),
    ("Integer", "integer"),
    ("Json", "json"),
    ("JsonBinary", "json_binary"),
    ("Money(None)", "money"),
    ("SmallInteger", "small_integer"),
    ("SmallUnsigned", "small_unsigned"),
    ("String(StringLen::None)", "string"),
    ("Text", "text"),
    ("Time", "time"),
    ("Timestamp", "timestamp"),
    ("TimestampWithTimeZone", "timestamp_with_time_zone"),
    ("TinyInteger", "tiny_integer"),
    ("TinyUnsigned", "tiny_unsigned"),
    ("Unsigned", "unsigned"),
    ("Uuid", "uuid"),
    ("Year", "year"),
];

// Those with parameters: what is written around them, and the function that takes them.
const SIZED: &[(&str, &str, &str)] = &[
    ("Array(RcOrArc::new(", "))", "array"),
    ("Binary(", ")", "binary_len"),
    ("Char(Some(", "))", "char_len"),
    ("Decimal(Some((", ")))", "decimal_len"),
    ("Enum(", ")", "enumeration"),
    ("Money(Some((", ")))", "money_len"),
    ("String(StringLen::N(", "))", "string_len"),
    ("VarBinary(StringLen::N(", "))", "var_binary"),
    ("custom(", ")", "custom"),
];

/// Whether `sea_orm_migration::schema` has a function of this name that makes a column.
pub(super) fn is_function(name: &str) -> bool {
    PLAIN.iter().any(|(_, function)| *function == name)
        || SIZED.iter().any(|(_, _, function)| *function == name)
}

/// `code` without the white space outside its strings.
pub(super) fn squeezed(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let (mut quoted, mut escaped) = (false, false);
    for c in code.chars() {
        if quoted || !c.is_whitespace() {
            out.push(c);
        }
        if c == '"' && !escaped {
            quoted = !quoted;
        }
        escaped = quoted && c == '\\' && !escaped;
    }
    out.replace(",)", ")")
}

/// What stands between `open` and `close` in `code`.
pub(super) fn between<'a>(code: &'a str, open: &str, close: &str) -> Option<&'a str> {
    code.strip_prefix(open)?.strip_suffix(close)
}

/// The column `name` of this type in a migration, and whether it is as unique as asked: some
/// functions have no way to say so.
pub(super) fn made(column_type: &str, name: &str, optional: bool, unique: bool) -> (String, bool) {
    let plain = PLAIN
        .iter()
        .find(|(given, _)| *given == column_type)
        .map(|(_, function)| (*function, String::new()));
    let found = plain.or_else(|| {
        SIZED.iter().find_map(|(open, close, function)| {
            let given = between(column_type, open, close)?;
            Some((*function, format!(", {given}")))
        })
    });
    let Some((function, given)) = found else {
        let null = if optional { "null" } else { "not_null" };
        let column =
            format!("ColumnDef::new_with_type(\"{name}\", ColumnType::{column_type}).{null}()");
        return (column, !unique);
    };
    let (ending, settled) = match (optional, unique) {
        (false, false) => ("", true),
        (false, true) if function != "custom" => ("_uniq", true),
        (false, true) => ("", false),
        (true, unique) => ("_null", !unique),
    };
    (format!("{function}{ending}(\"{name}\"{given})"), settled)
}

/// How a column is used, as far as it matters to a database.
#[derive(Clone, Copy, Default)]
pub(super) struct Use {
    /// Whether an index or a unique key is on it.
    pub keyed: bool,
    pub default: bool,
    /// Whether the database numbers the rows with it.
    pub counted: bool,
}

/// Why `engine` has no such column.
pub(super) fn refused(engine: Engine, column_type: &str, used: Use) -> Option<String> {
    let kind = column_type.split(['(', '{']).next().unwrap_or_default();
    let name = engine.name();
    let lacking: &[&str] = match engine {
        Engine::Sqlite => &[
            "Array", "Bit", "Cidr", "Inet", "Interval", "LTree", "MacAddr", "VarBit", "Vector",
            "Year",
        ],
        Engine::Mysql => &[
            "Array", "Cidr", "Inet", "Interval", "LTree", "MacAddr", "Vector",
        ],
        Engine::Postgres => &["Year"],
    };
    if lacking.contains(&kind) {
        return Some(format!("{name} has no column of the type `{kind}`"));
    }
    if engine == Engine::Postgres && kind == "Enum" {
        return Some(
            "PostgreSQL has to be given the type of a native enum before a table can use it, \
             which no generator does: write this migration by hand, with `create_type`, or store \
             the enum as text with db_type = \"String(StringLen::N(..))\""
                .to_owned(),
        );
    }
    let counts = ["SmallInteger", "Integer", "BigInteger"].contains(&kind);
    if engine == Engine::Postgres && used.counted && !counts {
        return Some(format!("{name} does not number rows with a `{kind}`"));
    }
    let counts = ["Integer", "BigInteger", "Unsigned", "BigUnsigned"].contains(&kind);
    if engine == Engine::Sqlite && used.counted && !counts {
        return Some(format!(
            "{name} does not number rows with a `{kind}`, only with an `Integer` or a `BigInteger`"
        ));
    }
    let long = ["Blob", "Json", "JsonBinary", "Text"].contains(&kind);
    if engine == Engine::Mysql && long && (used.keyed || used.default) {
        return Some(format!(
            "{name} takes no default and no key on a `{kind}` column: make it a `String` with a \
             length"
        ));
    }
    if engine == Engine::Postgres && kind == "Json" && used.keyed {
        return Some(format!(
            "{name} takes no key on a `Json` column: make it a `JsonBinary`, `jsonb` in a command"
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_column_is_made_with_the_function_for_its_type_or_with_the_type() {
        for (given, optional, unique, wanted, settled) in [
            ("JsonBinary", false, false, "json_binary(\"a\")", true),
            ("JsonBinary", true, true, "json_binary_null(\"a\")", false),
            (
                "String(StringLen::N(12))",
                false,
                true,
                "string_len_uniq(\"a\", 12)",
                true,
            ),
            (
                "Decimal(Some((20,4)))",
                true,
                false,
                "decimal_len_null(\"a\", 20,4)",
                true,
            ),
            (
                "Array(RcOrArc::new(ColumnType::Text))",
                false,
                false,
                "array(\"a\", ColumnType::Text)",
                true,
            ),
            (
                "custom(\"citext\")",
                false,
                true,
                "custom(\"a\", \"citext\")",
                false,
            ),
            (
                "Vector(Some(3))",
                true,
                false,
                "ColumnDef::new_with_type(\"a\", ColumnType::Vector(Some(3))).null()",
                true,
            ),
        ] {
            let made = made(given, "a", optional, unique);
            assert_eq!(made, (wanted.to_owned(), settled), "{given}");
        }
    }

    #[test]
    fn white_space_goes_except_in_a_string() {
        assert_eq!(
            squeezed("custom( \"double  precision\", ) "),
            "custom(\"double  precision\")"
        );
        assert_eq!(squeezed("a( \"\\\" b\" , 1 )"), "a(\"\\\" b\",1)");
    }

    #[test]
    fn each_database_refuses_only_what_it_does_not_have() {
        let plain = Use::default();
        let keyed = Use {
            keyed: true,
            ..plain
        };
        let counted = Use {
            counted: true,
            ..plain
        };
        for (given, used, wanted) in [
            (
                "Array(RcOrArc::new(ColumnType::Text))",
                plain,
                &[Engine::Sqlite, Engine::Mysql][..],
            ),
            ("Year", plain, &[Engine::Sqlite, Engine::Postgres]),
            ("Enum(\"Status\",[\"a\"])", plain, &[Engine::Postgres]),
            ("Text", plain, &[]),
            ("Text", keyed, &[Engine::Mysql]),
            ("Json", keyed, &[Engine::Postgres, Engine::Mysql]),
            ("JsonBinary", keyed, &[Engine::Mysql]),
            ("Unsigned", counted, &[Engine::Postgres]),
            ("SmallInteger", counted, &[Engine::Sqlite]),
            ("BigInteger", counted, &[]),
            ("custom(\"citext\")", keyed, &[]),
        ] {
            let refusing: Vec<Engine> = Engine::ALL
                .into_iter()
                .filter(|engine| refused(*engine, given, used).is_some())
                .collect();
            assert_eq!(refusing, wanted, "{given}");
        }
    }
}
