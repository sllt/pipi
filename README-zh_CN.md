 <div align="center">

   <img src="https://github.com/pipi-rs/pipi/assets/83390/992d215a-3cd3-42ee-a1c7-de9fd25a5bac"/>

   <h1>Pipi</h1>


   [![source](https://img.shields.io/badge/source-sllt/pipi-181717?logo=github)](https://github.com/sllt/pipi)
   [![framework crate](https://img.shields.io/crates/v/pipi-rs.svg)](https://crates.io/crates/pipi-rs)
   [![cli crate](https://img.shields.io/crates/v/pipi-cli.svg)](https://crates.io/crates/pipi-cli)
   [![Discord channel](https://img.shields.io/badge/discord-Join-us)](https://discord.gg/fTvyBzwKS8)

 </div>

[English](./README.md) · 中文 · [Français](./README.fr.md) · [Portuguese (Brazil)](./README-pt_BR.md) ・ [日本語](./README.ja.md) · [한국어](./README.ko.md) · [Русский](./README.ru.md) · [Español](./README.es.md)

Pipi 是一个用 Rust 编写的 Web 框架，类似于 Rails。Pipi 提供快速构建 Web 应用的功能，并且允许创建自定义任务，可以通过 CLI 运行。

## 特性

- **简单的 API**: 使用 Rust 的强类型系统确保安全性和可靠性。
- **快速开发**: 提供快速构建 Web 应用的工具和模板。
- **CLI 支持**: 可以创建和运行自定义 CLI 任务。
- **灵活性**: 支持自定义配置和扩展。

## 安装

从 crates.io 安装 Pipi CLI:

```sh
cargo install pipi-cli
cargo install sea-orm-cli # 仅使用数据库功能时需要
```

CLI crate 名称是 `pipi-cli`，安装后的命令仍然是 `pipi`。`pipi new` 生成的新项目会依赖 `pipi-rs` 框架 crate:

```toml
pipi = { package = "pipi-rs", version = "0.1.1" }
```

如果你在本地同时开发框架和新项目，可以用本地路径覆盖生成模板中的依赖来源:

```sh
PIPI_DEV_MODE_PATH=/absolute/path/to/pipi pipi new
```

## 快速开始

创建一个新的 Pipi 项目:

```sh
pipi new my_project
cd my_project
```

启动开发服务器:

```sh
cargo pipi start
```

## 贡献

欢迎对 Pipi 的贡献！请阅读 [CONTRIBUTING.md](CONTRIBUTING.md) 了解更多信息。

## 许可证

Pipi 在 MIT 许可证下发布。详情请参阅 [LICENSE](LICENSE)。

---

For more details, you can visit the [main README file](https://github.com/sllt/pipi/blob/master/README.md).
