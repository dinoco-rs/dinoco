<p align="center">
	<img src="https://dinoco.io/logo.png#gh-dark-mode-only" alt="Dinoco logo" width="220" />
	<img src="https://dinoco.io/logo.png#gh-light-mode-only" alt="Dinoco logo" width="220" style="filter: invert(1);" />
</p>

<h1 align="center">Dinoco</h1>

<p align="center">
	<strong>A modern Rust ecosystem for schema modeling, migrations, and database operations.</strong>
</p>

<p align="center">
  <a href="https://crates.io/crates/dinoco"><img src="https://img.shields.io/crates/v/dinoco.svg?color=black" alt="Crates.io"></a>
  <a href="https://dinoco.io"><img src="https://img.shields.io/badge/docs-dinoco.io-black.svg" alt="Docs"></a>
  <a href="https://github.com/dinoco-rs/dinoco/blob/master/LICENSE"><img src="https://img.shields.io/crates/l/dinoco.svg?color=black" alt="License"></a>
</p>

---

This repository brings together the project's core crates, the CLI, and the VS Code extension; the documentation lives at [dinoco.io](https://dinoco.io). **Dinoco** is focused on delivering a smooth, safe, and modern ORM experience for the Rust ecosystem.

## 🦖 The Dinoco ecosystem

Dinoco started as the tooling a developer who moved from TypeScript to Rust missed the most, and it is growing one focused crate at a time:

- **[Dinoco ORM](https://dinoco.io/docs/orm)** (this repository): schema-driven models, typed queries, and migrations for PostgreSQL, MySQL, and SQLite.
- **[Rekka](https://github.com/dinoco-rs/rekka)**: Redis-backed job queues, recurring workers, and a typed cache, safe to scale horizontally.

## 💖 Support the Project

**Dinoco** is and will always be open source, but ongoing development takes time, coffee, and a lot of dedication.

Be part of this journey, help accelerate the development of the best ORM for Rust.

<a href="https://www.buymeacoffee.com/theuszastro" target="_blank">
	<img src="https://cdn.buymeacoffee.com/buttons/v2/default-yellow.png" alt="Buy Me A Coffee" style="height: 60px; width: 217px;" />
</a>

## 🚀 Features

- **Type-safe:** Queries validated at compile time.
- **DinocoClient:** Built-in tools for automatic generation.
- **Migrations:** Practical version control for your database schema.
- **Watch changes:** Stream inserts, updates and deletes from the PostgreSQL WAL or the MySQL binlog.
- **Performance:** Built in Rust to be fast and memory-efficient.

## 📦 Installation

Add Dinoco to your `Cargo.toml` dependencies:

```toml
[dependencies]
dinoco = "2.2.6"
```

Dinoco requires Rust 1.95 or newer.

Upgrading from an earlier version: every generated to-one relation is now
`Option<Box<T>>`, so models stay small however many models they point to.
Regenerate the models with `dinoco models generate`; the
[release notes](https://dinoco.io/en-us/docs/orm/guide/release-notes#v2-2-1)
list the code changes.

### Cargo features

Every feature is enabled by default. An application that talks to a single
database can turn the others off to skip compiling their drivers:

```toml
[dependencies]
dinoco = { version = "2.2.6", default-features = false, features = ["postgres"] }
```

| Feature | Enables |
|---|---|
| `sqlite` | The SQLite adapter (bundled SQLite through `rusqlite`). |
| `postgres` | The PostgreSQL and PgBouncer adapters (`tokio-postgres`). |
| `mysql` | The MySQL adapter (`mysql_async`). |
| `watch` | `dinoco::watch`: streams model changes from the PostgreSQL WAL and the MySQL binlog. |
| `cli` | The `dinoco` command line tool, `TestAmbient` and `dinoco::codegen`. Enables every database. |

Without `cli`, `TestAmbient::create` returns an error instead of building the
in-memory test database, so generated `connect_test()` code still compiles.
If you also depend on `dinoco_engine`, disable its default features too.

## 📄 License

This project is licensed under the Apache License 2.0.

See [LICENSE](./LICENSE) for details.
