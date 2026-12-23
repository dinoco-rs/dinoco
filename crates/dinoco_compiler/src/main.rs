use std::env;
use std::io::{self, Read};

fn main() {
    let result = match env::args().nth(1) {
        Some(path) => dinoco_compiler::compile_project(&path).and_then(|project| {
            let mut summary = Vec::new();
            for database in project.databases().filter(|database| !project.is_fallback(&database.name)) {
                let schema = project.compile_database(&database.name)?;
                summary.push(format!(
                    "{}: {} enums, {} models",
                    database.name,
                    schema.enums().count(),
                    schema.models().count()
                ));
            }
            Ok(summary.join("\n"))
        }),
        None => {
            let mut source = String::new();
            if let Err(err) = io::stdin().read_to_string(&mut source) {
                eprintln!("failed to read stdin: {err}");
                std::process::exit(1);
            }
            dinoco_compiler::compile(&source)
                .map(|schema| format!("{} enums, {} models", schema.enums().count(), schema.models().count()))
        }
    };

    match result {
        Ok(summary) => println!("compiled:\n{summary}"),
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    }
}
