use syn::{GenericArgument, PathArguments, Type};

fn peel(ty: &Type) -> &Type {
    match ty {
        Type::Group(group) => peel(&group.elem),
        Type::Paren(paren) => peel(&paren.elem),
        other => other,
    }
}

fn last_segment(ty: &Type) -> Option<String> {
    match peel(ty) {
        Type::Path(path) => path.path.segments.last().map(|s| s.ident.to_string()),
        _ => None,
    }
}

fn option_inner(ty: &Type) -> Option<&Type> {
    let Type::Path(path) = peel(ty) else {
        return None;
    };
    let names: Vec<String> = path
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    let is_option = matches!(
        names
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice(),
        ["Option"] | ["std" | "core", "option", "Option"]
    );
    if !is_option {
        return None;
    }
    let PathArguments::AngleBracketed(args) = &path.path.segments.last()?.arguments else {
        return None;
    };
    match args.args.first()? {
        GenericArgument::Type(inner) => Some(inner),
        _ => None,
    }
}

pub(crate) fn unwrap_options(mut ty: &Type) -> (usize, &Type) {
    let mut depth = 0;
    while let Some(inner) = option_inner(ty) {
        depth += 1;
        ty = inner;
    }
    (depth, ty)
}

pub(crate) fn is_number(ty: &Type) -> bool {
    matches!(
        last_segment(ty).as_deref(),
        Some(
            "u8" | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "usize"
                | "i8"
                | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "isize"
                | "f32"
                | "f64"
        )
    )
}

pub(crate) fn is_sequence(ty: &Type) -> bool {
    matches!(peel(ty), Type::Array(_) | Type::Slice(_))
        || matches!(
            last_segment(ty).as_deref(),
            Some("Vec" | "VecDeque" | "HashSet" | "BTreeSet" | "IndexSet")
        )
}
