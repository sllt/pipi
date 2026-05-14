 <div align="center">

   <img src="https://github.com/pipi-rs/pipi/assets/83390/992d215a-3cd3-42ee-a1c7-de9fd25a5bac"/>

   <h1>Welcome to Pipi</h1>

   <h3>
   <!-- <snip id="description" inject_from="yaml"> -->
🚂 Pipi is Rust on Rails.
<!--</snip> -->
   </h3>

   [![source](https://img.shields.io/badge/source-sllt/pipi-181717?logo=github)](https://github.com/sllt/pipi)
   [![framework crate](https://img.shields.io/crates/v/pipi-rs.svg)](https://crates.io/crates/pipi-rs)
   [![cli crate](https://img.shields.io/crates/v/pipi-cli.svg)](https://crates.io/crates/pipi-cli)
   [![Discord channel](https://img.shields.io/badge/discord-Join-us)](https://discord.gg/fTvyBzwKS8)

 </div>


English · [中文](./README-zh_CN.md) · [Français](./README.fr.md) · [Portuguese (Brazil)](./README-pt_BR.md) ・ [日本語](./README.ja.md) · [한국어](./README.ko.md) · [Русский](./README.ru.md) · [Español](./README.es.md)


## What's Pipi?
`Pipi` is strongly inspired by Rails. If you know Rails and Rust, you'll feel at home. If you only know Rails and new to Rust, you'll find Pipi refreshing. We do not assume you know Rails.

For a deeper dive into how Pipi works, including detailed guides, examples, and API references, check out our [documentation website](https://pipi.rs).


## Features of Pipi:

* `Convention Over Configuration:` Similar to Ruby on Rails, Pipi emphasizes simplicity and productivity by reducing the need for boilerplate code. It uses sensible defaults, allowing developers to focus on writing business logic rather than spending time on configuration.

* `Rapid Development:` Aim for high developer productivity, Pipi’s design focuses on reducing boilerplate code and providing intuitive APIs, allowing developers to iterate quickly and build prototypes with minimal effort.

* `ORM Integration:` Model your business with robust entities, eliminating the need to write SQL. Define relationships, validation, and custom logic directly on your entities for enhanced maintainability and scalability.

* `Controllers`: Handle web requests parameters, body, validation, and render a response that is content-aware. We use Axum for the best performance, simplicity, and extensibility. Controllers also allow you to easily build middlewares, which can be used to add logic such as authentication, logging, or error handling before passing requests to the main controller actions.

* `Views:` Pipi can integrate with templating engines to generate dynamic HTML content from templates.

* `Background Jobs:` Perform compute or I/O intensive jobs in the background with a Redis backed queue, or with threads. Implementing a worker is as simple as implementing a perform function for the Worker trait.

* `Scheduler:` Simplifies the traditional, often cumbersome crontab system, making it easier and more elegant to schedule tasks or shell scripts.

* `Mailers:` A mailer will deliver emails in the background using the existing pipi background worker infrastructure. It will all be seamless for you.

* `Storage:` In Pipi Storage, we facilitate working with files through multiple operations. Storage can be in-memory, on disk, or use cloud services such as AWS S3, GCP, and Azure.

* `Cache:` Pipi provides an cache layer to improve application performance by storing frequently accessed data.

So see more Pipi features, check out our [documentation website](https://pipi.rs/docs/getting-started/tour/).



## Getting Started

### Installation

Install the Pipi CLI from crates.io:

<!-- <snip id="quick-installation-command" inject_from="yaml" template="sh"> -->
```sh
cargo install pipi-cli
cargo install sea-orm-cli # Only when DB is needed
```
<!-- </snip> -->

The crate is named `pipi-cli`, but it installs the `pipi` command. Generated
apps use the `pipi-rs` framework crate:

```toml
pipi = { package = "pipi-rs", version = "0.1.1" }
```

When developing the framework and a generated app together, point new projects
at a local checkout instead:

```sh
PIPI_DEV_MODE_PATH=/absolute/path/to/pipi pipi new
```

Now you can create your new app (choose "`SaaS` app").


<!-- <snip id="pipi-cli-new-from-template" inject_from="yaml" template="sh"> -->
```sh
❯ pipi new
✔ ❯ App name? · myapp
✔ ❯ What would you like to build? · Saas App with client side rendering
✔ ❯ Select a DB Provider · Sqlite
✔ ❯ Select your background worker type · Async (in-process tokio async tasks)

🚂 Pipi app generated successfully in:
myapp/

- assets: You've selected `clientside` for your asset serving configuration.

Next step, build your frontend:
  $ cd frontend/
  $ npm install && npm run build
```
<!-- </snip> -->
