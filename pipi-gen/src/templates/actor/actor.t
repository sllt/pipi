{% set module_name = name | snake_case -%}
{% set struct_name = module_name | pascal_case -%}
to: "src/actors/{{module_name}}.rs"
skip_exists: true
message: "Actor `{{struct_name}}Actor` was added successfully."
injections:
- into: "src/actors/mod.rs"
  append: true
  content: "pub mod {{ module_name }};"
{%- if not pinned %}
- into: "src/app.rs"
  before: "// actors-inject"
  content: "        reg.spawn_service(\"{{module_name}}\", crate::actors::{{module_name}}::{{struct_name}}Actor::default).await?;"
{%- endif %}
---
#![allow(clippy::missing_const_for_fn)]
{%- if pinned %}
use std::{cell::RefCell, rc::Rc};

use pipi::runtime::NamedActor;
use taozi::prelude::*;

/// Tier B (`Pinned`, `!Send`) actor.
///
/// Register inside `Hooks::register_runtime` after setting `runtime.pinned_shards >= 1`:
/// ```rust,ignore
/// reg.spawn_pinned_actor(
///     taozi::ShardId(0),
///     "{{module_name}}",
///     crate::actors::{{module_name}}::{{struct_name}}Actor::default,
///     pipi::runtime::RuntimeRegistry::service_options("{{module_name}}"),
/// )
/// .await?;
/// ```
#[derive(Actor, Default)]
pub struct {{struct_name}}Actor {
    items: Rc<RefCell<Vec<String>>>,
}

#[messages]
impl {{struct_name}}Actor {
    pub fn push(&mut self, item: String) -> usize {
        let mut items = self.items.borrow_mut();
        items.push(item);
        items.len()
    }

    pub fn count(&mut self) -> usize {
        self.items.borrow().len()
    }
}

impl NamedActor for {{struct_name}}Actor {
    const PATH: &'static str = "pipi/app/{{module_name}}";
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn can_handle_pinned_messages() {
        let sys = taozi::ActorSystem::try_builder("test_{{module_name}}")
            .expect("valid node name")
            .worker_count(1)
            .pinned_shards(1)
            .build();

        let actor = sys
            .spawn_pinned(
                taozi::ShardId(0),
                {{struct_name}}Actor::default,
                SpawnOptions::new(),
            )
            .await
            .expect("spawn pinned actor");

        let count = actor
            .call_timeout(
                Push {
                    item: "hello".to_string(),
                },
                Duration::from_secs(2),
            )
            .await
            .expect("push");
        assert_eq!(count, 1);

        let total = actor
            .call_timeout(Count, Duration::from_secs(2))
            .await
            .expect("count");
        assert_eq!(total, 1);

        let _ = sys.shutdown(Duration::from_secs(2)).await;
    }
}
{%- else %}
use pipi::runtime::NamedActor;
use taozi::prelude::*;

#[derive(Actor, Default)]
pub struct {{struct_name}}Actor {
    counter: u64,
}

#[messages]
impl {{struct_name}}Actor {
    pub fn increment(&mut self, delta: u64) -> u64 {
        self.counter += delta;
        self.counter
    }

    pub fn get(&mut self) -> u64 {
        self.counter
    }
}

impl NamedActor for {{struct_name}}Actor {
    const PATH: &'static str = "pipi/app/{{module_name}}";
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn can_handle_messages() {
        let sys = taozi::ActorSystem::try_builder("test_{{module_name}}")
            .expect("valid node name")
            .worker_count(1)
            .build();

        let actor = sys
            .spawn_actor({{struct_name}}Actor::default())
            .await
            .expect("spawn actor");

        let value = actor
            .call_timeout(Increment { delta: 2 }, Duration::from_secs(2))
            .await
            .expect("increment");
        assert_eq!(value, 2);

        let current = actor
            .call_timeout(Get, Duration::from_secs(2))
            .await
            .expect("get");
        assert_eq!(current, 2);

        let _ = sys.shutdown(Duration::from_secs(2)).await;
    }
}
{%- endif %}
