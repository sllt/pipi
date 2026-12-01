to: "src/actors/mod.rs"
skip_exists: true
message: "Actors module initialized."
injections:
- into: "src/lib.rs"
  append: true
  content: "pub mod actors;"
---
