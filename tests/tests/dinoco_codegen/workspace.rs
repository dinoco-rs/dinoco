//! The files `dinoco models generate` writes for a workspace: flat for one
//! database; per database, prefixed, with the models they share once, for
//! several.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use dinoco_codegen::prelude::*;
use dinoco_codegen::{DatabaseModels, compile_workspace, render_workspace};
use dinoco_compiler::compile_project;
use tempfile::tempdir;

/// A project whose databases read their own folders under `entities/`.
struct Project {
    dir: tempfile::TempDir,
}

impl Project {
    fn new(schema: &str, folders: &[(&str, &str)]) -> Self {
        let dir = tempdir().expect("project");
        fs::write(dir.path().join("schema.dinoco"), schema).expect("schema");
        for (folder, models) in folders {
            fs::create_dir_all(dir.path().join(folder)).expect("folder");
            fs::write(dir.path().join(folder).join("models.dinoco"), models).expect("models");
        }
        Self { dir }
    }

    fn project(&self) -> dinoco_compiler::Project {
        compile_project(self.dir.path().join("schema.dinoco")).expect("project")
    }

    fn render(
        &self,
        workspace: Option<&str>,
        transformers: &Transformers,
    ) -> anyhow::Result<BTreeMap<PathBuf, String>> {
        let project = self.project();
        let databases = compile_workspace(&project, workspace, &[])?;
        render_workspace(&project, workspace, &databases, transformers, false)
    }
}

type Transformers<'a> = dinoco_codegen::Transformers<'a>;

fn paths(files: &BTreeMap<PathBuf, String>) -> Vec<String> {
    files.keys().map(|path| path.to_string_lossy().replace('\\', "/")).collect()
}

fn file<'a>(files: &'a BTreeMap<PathBuf, String>, path: &str) -> &'a str {
    files.get(Path::new(path)).unwrap_or_else(|| panic!("{path} is not generated: {:?}", paths(files)))
}

const MULTI: &str = r#"
database Main {
    database = "postgresql"
    database_url = env("MAIN_URL")
    models_folder = "entities/main"
}

database Billing {
    database = "postgresql"
    database_url = env("BILLING_URL")
    models_folder = "entities/billing"
    prefix = "billing"
}

workspace {
    dev { database Main }
    prod {
        with_multi_database true
        databases [Main, Billing]
    }
}
"#;

const MAIN_MODELS: &str = r#"
enum Currency { BRL USD }

model Country {
    code String @id
    name String
}

model User {
    id       String @id
    country  String
}

model Invoice {
    id       String   @id
    currency Currency
}
"#;

const BILLING_MODELS: &str = r#"
enum Currency { BRL USD }

model Country {
    code String @id
    name String
}

model Invoice {
    id      String   @id
    amount  Integer
    charges Charge[]
}

model Charge {
    id         String  @id
    invoice_id String
    invoice    Invoice? @relation(fields: [invoice_id], references: [id])
}
"#;

#[test]
fn one_database_generates_flat_models() {
    let project = Project::new(MULTI, &[("entities/main", MAIN_MODELS), ("entities/billing", BILLING_MODELS)]);
    let files = project.render(Some("dev"), &[]).expect("dev workspace");

    assert_eq!(
        paths(&files),
        [
            "dinoco/mod.rs",
            "dinoco/models/country.rs",
            "dinoco/models/invoice.rs",
            "dinoco/models/mod.rs",
            "dinoco/models/user.rs",
        ]
    );
    let invoice = file(&files, "dinoco/models/invoice.rs");
    assert!(invoice.contains("pub struct Invoice {"), "{invoice}");
    assert!(!invoice.contains("database ="), "one database needs no routing: {invoice}");
    assert!(file(&files, "dinoco/models/mod.rs").contains("pub enum Currency"));
}

#[test]
fn several_databases_prefix_their_models_and_share_the_identical_ones() {
    let project = Project::new(MULTI, &[("entities/main", MAIN_MODELS), ("entities/billing", BILLING_MODELS)]);
    let files = project.render(Some("prod"), &[]).expect("prod workspace");

    assert_eq!(
        paths(&files),
        [
            "dinoco/mod.rs",
            "dinoco/models/billing/billing_charge.rs",
            "dinoco/models/billing/billing_invoice.rs",
            "dinoco/models/billing/mod.rs",
            "dinoco/models/main/invoice.rs",
            "dinoco/models/main/mod.rs",
            "dinoco/models/main/user.rs",
            "dinoco/models/mod.rs",
            "dinoco/models/shared/country.rs",
            "dinoco/models/shared/mod.rs",
        ]
    );

    assert_eq!(
        file(&files, "dinoco/models/mod.rs"),
        "pub mod shared;\npub mod main;\npub mod billing;\n\npub use shared::*;\npub use main::*;\npub use billing::*;\n"
    );

    // Declared the same in both, `Country` is generated once, unprefixed,
    // and read from either database.
    let country = file(&files, "dinoco/models/shared/country.rs");
    assert!(country.contains("pub struct Country {"), "{country}");
    assert!(country.contains("#[dinoco(database = \"Main\")]\n#[dinoco(database = \"Billing\")]"), "{country}");
    // `Currency` too, in the shared module.
    assert!(file(&files, "dinoco/models/shared/mod.rs").contains("pub enum Currency"));
    assert!(!file(&files, "dinoco/models/billing/mod.rs").contains("enum"));

    // Main's own models keep their names; Billing's take its prefix, and so
    // do the references to them.
    let main_invoice = file(&files, "dinoco/models/main/invoice.rs");
    assert!(main_invoice.contains("#[dinoco(database = \"Main\")]\npub struct Invoice {"), "{main_invoice}");
    assert!(main_invoice.contains("pub currency: Currency,"), "{main_invoice}");
    let billing_invoice = file(&files, "dinoco/models/billing/billing_invoice.rs");
    assert!(
        billing_invoice.contains("#[dinoco(database = \"Billing\")]\npub struct BillingInvoice {"),
        "{billing_invoice}"
    );
    assert!(
        billing_invoice.contains("#[dinoco(table_name = \"invoice\")]"),
        "the table keeps its name: {billing_invoice}"
    );
    let charge = file(&files, "dinoco/models/billing/billing_charge.rs");
    assert!(charge.contains("pub struct BillingCharge {"), "{charge}");
    assert!(charge.contains("pub invoice: Option<Box<BillingInvoice>>,"), "{charge}");
    assert!(file(&files, "dinoco/models/billing/mod.rs").starts_with("#[allow(unused_imports)]\nuse super::*;\n\n"));

    let dinoco_mod = file(&files, "dinoco/mod.rs");
    assert!(dinoco_mod.contains("pub enum Database {\n    Main,\n    Billing,\n}"), "{dinoco_mod}");
}

#[test]
fn a_model_that_names_a_database_own_model_is_not_shared() {
    // `Tag` is the same text in both, but it points at `Owner`, which differs:
    // sharing it would leave the relation pointing at two models.
    let main = "model Owner { id String @id name String tags Tag[] }\nmodel Tag { id String @id owner_id String owner Owner? @relation(fields: [owner_id], references: [id]) }\n";
    let billing = "model Owner { id String @id tags Tag[] }\nmodel Tag { id String @id owner_id String owner Owner? @relation(fields: [owner_id], references: [id]) }\n";
    let project = Project::new(MULTI, &[("entities/main", main), ("entities/billing", billing)]);
    let files = project.render(Some("prod"), &[]).expect("prod");

    assert!(!paths(&files).iter().any(|path| path.contains("shared")), "{:?}", paths(&files));
    assert!(file(&files, "dinoco/models/billing/billing_tag.rs").contains("pub owner: Option<Box<BillingOwner>>,"));
    assert!(file(&files, "dinoco/models/main/tag.rs").contains("pub owner: Option<Box<Owner>>,"));
}

#[test]
fn two_databases_cannot_generate_the_same_name() {
    let schema = MULTI.replace("    prefix = \"billing\"\n", "");
    let project = Project::new(&schema, &[("entities/main", MAIN_MODELS), ("entities/billing", BILLING_MODELS)]);
    let error = project.render(Some("prod"), &[]).expect_err("`Invoice` differs and has no prefix");
    let message = error.to_string();
    assert!(message.contains("databases `Main` and `Billing` would both generate `Invoice`"), "{message}");
    assert!(message.contains("give one of them a `prefix`"), "{message}");
}

#[test]
fn each_database_runs_its_own_transformer() {
    let project = Project::new(MULTI, &[("entities/main", MAIN_MODELS), ("entities/billing", BILLING_MODELS)]);
    let main = Transformer::new().on_model(|model| model.attrs().push(Attribute::derive("Hash")));
    let billing = Transformer::new().on_model(|model| {
        model.imports().push("use billing::Audit;");
        model.attrs().push(Attribute::new("billing_audit"));
    });
    let transformers: &Transformers = &[("Main", &main), ("Billing", &billing)];
    let files = project.render(Some("prod"), transformers).expect("prod");

    let user = file(&files, "dinoco/models/main/user.rs");
    assert!(user.contains(", Hash)]"), "{user}");
    assert!(!user.contains("billing_audit"), "{user}");
    let charge = file(&files, "dinoco/models/billing/billing_charge.rs");
    assert!(charge.contains("use billing::Audit;"), "{charge}");
    assert!(charge.contains("#[billing_audit]"), "{charge}");
    assert!(!charge.contains("Hash"), "{charge}");
    // The transformer sees a database's models by their generated names.
    let names = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let seen = std::rc::Rc::clone(&names);
    let probe = Transformer::new().on_model(move |model| seen.borrow_mut().push(model.name().to_string()));
    project.render(Some("prod"), &[("Billing", &probe)]).expect("prod");
    assert_eq!(*names.borrow(), ["BillingInvoice", "BillingCharge"]);

    // A shared model is transformed by the first database that declares it.
    let country = file(&files, "dinoco/models/shared/country.rs");
    assert!(country.contains(", Hash)]"), "{country}");
    assert!(!country.contains("billing_audit"), "{country}");
}

#[test]
fn compile_workspace_reads_a_saved_copy_of_models_when_asked() {
    let project = Project::new(MULTI, &[("entities/main", MAIN_MODELS), ("entities/billing", BILLING_MODELS)]);
    let compiled = project.project();
    let saved = compiled.saved_schema_dir("Main");
    fs::create_dir_all(&saved).expect("saved copy");
    fs::write(saved.join("models.dinoco"), "model Legacy { id String @id }\n").expect("saved model");

    let databases: Vec<DatabaseModels> = compile_workspace(&compiled, Some("dev"), &[("Main", "Main")]).expect("dev");
    assert_eq!(databases.len(), 1);
    assert_eq!(databases[0].name, "Main");
    assert_eq!(databases[0].schema.models().map(|model| model.name.as_str()).collect::<Vec<_>>(), ["Legacy"]);

    let current = compile_workspace(&compiled, Some("prod"), &[]).expect("prod");
    assert_eq!(current.iter().map(|database| database.name.as_str()).collect::<Vec<_>>(), ["Main", "Billing"]);
}
