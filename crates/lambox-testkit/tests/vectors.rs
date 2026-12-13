use lambox_testkit::{check_vector_file, load_vector_files, schema_dir};

#[test]
fn every_vector_file_conforms_to_its_schema_and_type() {
    let schemas = schema_dir();
    let files = load_vector_files(&schemas.join("vectors")).expect("the vectors load");
    assert!(
        !files.is_empty(),
        "no vector files found in {}",
        schemas.display()
    );

    let mut failures = Vec::new();
    for (path, file) in &files {
        let found = check_vector_file(&schemas, file);
        if found.is_empty() && file.cases.iter().all(|c| !c.valid) {
            failures.push(format!("{}: has no valid case", path.display()));
        }
        failures.extend(found);
    }
    assert!(
        failures.is_empty(),
        "vector failures:\n{}",
        failures.join("\n")
    );
}

#[test]
fn every_schema_has_a_vector_file() {
    let schemas = schema_dir();
    let covered: Vec<String> = load_vector_files(&schemas.join("vectors"))
        .expect("the vectors load")
        .into_iter()
        .map(|(_, f)| f.type_name)
        .collect();
    let mut missing = Vec::new();
    for entry in std::fs::read_dir(&schemas)
        .expect("schema/ exists")
        .flatten()
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(ty) = name.strip_suffix(".schema.json")
            && !covered.iter().any(|c| c == ty)
        {
            missing.push(ty.to_owned());
        }
    }
    assert!(missing.is_empty(), "schemas without vectors: {missing:?}");
}
