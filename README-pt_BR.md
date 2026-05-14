 <div align="center">

   <img src="https://github.com/pipi-rs/pipi/assets/83390/992d215a-3cd3-42ee-a1c7-de9fd25a5bac"/>

   <h1>Bem-vindo ao Pipi</h1>

   <h3>
   <!-- <snip id="description" inject_from="yaml"> -->
🚂 Pipi is Rust on Rails.
<!--</snip> -->
   </h3>

   [![crate](https://img.shields.io/crates/v/pipi-rs.svg)](https://crates.io/crates/pipi-rs)
   [![docs](https://docs.rs/pipi-rs/badge.svg)](https://docs.rs/pipi-rs)
   [![Discord channel](https://img.shields.io/badge/discord-Join-us)](https://discord.gg/fTvyBzwKS8)

 </div>

[English](./README.md) · [中文](./README-zh_CN.md) · [Français](./README.fr.md) · Portuguese (Brazil) ・ [日本語](./README.ja.md) · [한국어](./README.ko.md) · [Русский](./README.ru.md) · [Español](./README.es.md)


## O que é o Pipi?
`Pipi` é fortemente inspirado no Rails. Se você conhece Rails e Rust, se sentirá em casa. Se você só conhece Rails e é novo em Rust, achará o Pipi refrescante. Não presumimos que você conheça o Rails.

Para uma imersão mais profunda em como o Pipi funciona, incluindo guias detalhados, exemplos e referências da API, confira nosso [site de documentação](https://pipi.rs).


## Recursos do Pipi:

* `Convenção sobre Configuração:` Semelhante ao Ruby on Rails, o Pipi enfatiza simplicidade e produtividade ao reduzir a necessidade de código boilerplate. Ele utiliza padrões sensatos, permitindo que os desenvolvedores se concentrem em escrever a lógica de negócios em vez de perder tempo com configuração.

* `Desenvolvimento Rápido:` Com o objetivo de alta produtividade para o desenvolvedor, o design do Pipi se concentra em reduzir código boilerplate e fornecer APIs intuitivas, permitindo que os desenvolvedores iteren rapidamente e construam protótipos com esforço mínimo.

* `Integração ORM:` Modele seu negócio com entidades robustas, eliminando a necessidade de escrever SQL. Defina relacionamentos, validações e lógica personalizada diretamente em suas entidades para melhorar a manutenção e escalabilidade.

* `Controladores:` Manipule os parâmetros de solicitações web, corpo, validação e renderize uma resposta que é consciente do conteúdo. Usamos Axum para o melhor desempenho, simplicidade e extensibilidade. Os controladores também permitem que você construa facilmente middlewares, que podem ser usados para adicionar lógica como autenticação, registro ou tratamento de erros antes de passar as solicitações para as ações principais do controlador.

* `Views:` O Pipi pode se integrar com mecanismos de template para gerar conteúdo HTML dinâmico a partir de templates.

* `Trabalhos em segundo plano:` Realize trabalhos intensivos de computação ou I/O em segundo plano com uma fila baseada em Redis ou com threads. Implementar um trabalhador é tão simples quanto implementar uma função de execução para o trait Worker.

* `Scheduler:` Simplifica o tradicional e frequentemente complicado sistema crontab, tornando mais fácil e elegante agendar tarefas ou scripts shell.

* `Mailers:` Um mailer entregará e-mails em segundo plano usando a infraestrutura de trabalhador existente do pipi. Tudo será transparente para você.

* `Armazenamento:` No Armazenamento do Pipi, facilitamos o trabalho com arquivos por meio de várias operações. O armazenamento pode ser em memória, no disco ou utilizar serviços em nuvem, como AWS S3, GCP e Azure.

* `Cache:` O Pipi fornece uma camada de cache para melhorar o desempenho da aplicação armazenando dados acessados frequentemente.

Para ver mais recursos do Pipi, confira nosso [site de documentação](https://pipi.rs/docs/getting-started/tour/).



## Começando
<!-- <snip id="quick-installation-command" inject_from="yaml" template="sh"> -->
```sh
cargo install pipi
cargo install sea-orm-cli # Only when DB is needed
```
<!-- </snip> -->

Agora você pode criar seu novo aplicativo (escolha "`SaaS` app").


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

 Agora execute `cd` no seu `myapp` e inicie seu aplicativo:
<!-- <snip id="starting-the-server-command-with-output" inject_from="yaml" template="sh"> -->
```sh
$ cargo pipi start

                      ▄     ▀
                                ▀  ▄
                  ▄       ▀     ▄  ▄ ▄▀
                                    ▄ ▀▄▄
                        ▄     ▀    ▀  ▀▄▀█▄
                                          ▀█▄
▄▄▄▄▄▄▄  ▄▄▄▄▄▄▄▄▄   ▄▄▄▄▄▄▄▄▄▄▄ ▄▄▄▄▄▄▄▄▄ ▀▀█
██████  █████   ███ █████   ███ █████   ███ ▀█
██████  █████   ███ █████   ▀▀▀ █████   ███ ▄█▄
██████  █████   ███ █████       █████   ███ ████▄
██████  █████   ███ █████   ▄▄▄ █████   ███ █████
██████  █████   ███  ████   ███ █████   ███ ████▀
  ▀▀▀██▄ ▀▀▀▀▀▀▀▀▀▀  ▀▀▀▀▀▀▀▀▀▀  ▀▀▀▀▀▀▀▀▀▀ ██▀
      ▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
                https://pipi.rs

listening on port 5150
```
<!-- </snip> -->

## Impulsionado pelo Pipi
+ [SpectralOps](https://spectralops.io) - vários serviços impulsionados pelo framework Pipi
+ [Nativish](https://nativi.sh) - backend do aplicativo impulsionado pelo framework Pipi

## Contribuidores ✨
Agradecimentos a essas pessoas maravilhosas:

<a href="https://github.com/pipi-rs/pipi/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=pipi-rs/pipi" />
</a>
