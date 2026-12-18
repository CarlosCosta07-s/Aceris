<p align="center">
  <img src="assets/icon/png/aceris-256.png" alt="Ícone do Aceris: uma acerola" width="160">
</p>

<h1 align="center">Aceris</h1>

<p align="center">
  Um emulador de um certo console de 2 telas para PC e Android, com núcleo atual em Rust e arquitetura multilíngue.
</p>

> **Teste imediato:** o roteiro do APK Android atual e as próximas transposições priorizadas do Azahar estão em [docs/TESTAR_AGORA.md](docs/TESTAR_AGORA.md).

> **Estado de desenvolvimento em 06/12/2026.** O homebrew Lua Player Plus Cookie Clicker (CIA NoCrypto, fornecido localmente pelo mantenedor) já passou da abertura, exibiu o menu nas duas telas e entrou em gameplay básico em ensaio headless reproduzível: oito toques produziram “8 COOKIES” no HUD. O ensaio de 1.000 quadros não representa velocidade em tempo real; medições anteriores ficaram em aproximadamente 3,5 quadros/s. Áudio audível, execução em Android físico e compatibilidade de jogos comerciais permanecem sem validação. O CIA não é incluído no repositório ou na CI.

> **Validação de CI em 06/12/2026:** o workflow [47680117007](https://github.com/CarlosCosta07-s/Aceris/actions/runs/47680117007), no commit `37fda6dd919480e464f96b0b947fc2002669e5b4`, concluiu com sucesso em Linux, Windows e macOS: Rustfmt, build do workspace, testes completos, testes/lint do backend gráfico, testes de benchmark, Clippy, build Release do benchmark e perfilamento standalone. O perfilamento de despacho MMU traduzido foi executado no Ubuntu; o perfilamento de acessos esparsos à memória GPU passou nos três sistemas. O build Android ARM64 também passou. Workflows separados de diagnóstico de inicialização em emuladores Android API 30/34/36 ([47680117046](https://github.com/CarlosCosta07-s/Aceris/actions/runs/47680117046)) e geração do APK ARM64 ([47680116996](https://github.com/CarlosCosta07-s/Aceris/actions/runs/47680116996)) também concluíram com sucesso. Esses resultados não comprovam execução em aparelho físico, áudio funcional ou compatibilidade com jogos comerciais.

O Aceris possui núcleo ARM11/Thumb, MMU/TLB, VFPv2, memória/cache esparsa, loaders CIA/NCSD/NCCH/3DSX, kernel/SVC/IPC parcial, serviços HLE, GPU PICA200 em evolução (incluindo a unidade procedural conectada ao TEV), DSP HLE e frontends nativos. O loader já integra stores de chaves fornecidas pelo usuário e SEEDDB no caminho normal de NCSD/CIA, mas nenhum jogo comercial criptografado foi validado. O homebrew Cookie Clicker já percorreu a cadeia guest → HID/GSP → PICA200 → LCD e demonstrou gameplay básico headless (oito toques produziram oito cookies), mas ainda está muito abaixo de tempo real; áudio audível e execução em Android físico não foram validados. Consulte o [roadmap](docs/ROADMAP.md), [arquitetura](docs/ARCHITECTURE.md), [frontends](docs/FRONTENDS.md), [pesquisa técnica](docs/INDEPENDENT_RESEARCH.md), [tabelas PICA200](docs/AZAHAR_PICA_REGISTER_COMPATIBILITY.md) e [benchmark](docs/PERFORMANCE_TESTING.md).

O nome vem da **acerola**, a pequena fruta vermelha cheia de energia.

## Princípios

- **Desenvolvimento multilíngue.** A exigência de implementar 100% do produto em Rust foi revogada em 17/12/2026. Todo o código que já existe em Rust será preservado; não haverá reescrita geral por causa dessa decisão. Novos componentes podem ser desenvolvidos em outras linguagens.
- **Linguagem adequada para cada subsistema.** Rust continua sendo uma opção e permanece no núcleo atual. C, C++, C#, Java, Kotlin e outras linguagens também podem ser escolhidas quando oferecerem vantagens concretas de desempenho, integração com a plataforma, bibliotecas, ferramentas ou manutenção.
- **Integração explícita.** Componentes em linguagens diferentes devem se comunicar por contratos bem definidos, como APIs, FFI/ABI, JNI ou IPC, conforme a necessidade. Limites de memória, ownership, erros, threads e ciclo de vida precisam ser documentados e testados.
- **PC e Android.** O projeto pode compartilhar o núcleo e as regras de emulação existentes, mas não precisa forçar a mesma linguagem nas camadas específicas de cada plataforma.
- **Referências e licenças.** Código derivado do Azahar ou de qualquer outro projeto deve respeitar a licença do arquivo de origem, preservar os avisos obrigatórios e ter sua proveniência registrada em [docs/AZAHAR_PROVENANCE.md](docs/AZAHAR_PROVENANCE.md).
- **Sem conteúdo protegido.** O projeto não inclui nem distribui jogos, firmware ou chaves. Você precisa usar arquivos obtidos legalmente dos seus próprios dispositivos.
## Estrutura

```
aceris/
├── crates/
│   ├── aceris-common/    erros e utilitários compartilhados
│   ├── aceris-core/      núcleo de emulação (CPU, memória, loader, sistema)
│   ├── aceris-graphics/  apresentação host Vulkan/OpenGL via wgpu
│   └── aceris-gl/        contexto EGL/OpenGL offscreen por carga dinâmica
├── frontends/
│   ├── desktop/          binário `aceris` com backends X11, Win32 e Cocoa
│   └── android/          NativeActivity e biblioteca Rust nativa (cdylib)
├── assets/icon/          ícone (SVG, PNGs, .ico)
├── tools/                scripts de desenvolvimento
└── docs/                 arquitetura, roadmap, pesquisa e benchmark
```

Mais detalhes em [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md),
[docs/ROADMAP.md](docs/ROADMAP.md), [docs/INDEPENDENT_RESEARCH.md](docs/INDEPENDENT_RESEARCH.md),
no [estudo de referências de desempenho](docs/PERFORMANCE_REFERENCE_STUDY.md),
no guia de [personalização e frontends](docs/FRONTENDS.md), no guia de
[capas personalizadas da biblioteca](docs/GAME_ARTWORK.md) e na documentação de
[fontes e licenças](docs/FONTS.md).

## Compilando

Requer o [Rust](https://rustup.rs) estável **1.87 ou mais recente**, conforme `rust-version` no workspace.

```sh
cargo build            # compila núcleo e frontend desktop
cargo test --workspace # roda os testes
cargo run -- --help    # executa o frontend desktop
cargo run -- --selftest # roda o autoteste da CPU
```

### Android

```sh
rustup target add aarch64-linux-android
cargo install cargo-ndk
cargo ndk -t arm64-v8a build -p aceris-android --release
```

É necessário ter o Android NDK instalado (`ANDROID_NDK_HOME`). O projeto inclui NativeActivity em Rust, manifesto e lógica nativa. A CI compila ARM64 e já produz um APK de desenvolvimento; instalação, ciclo de vida, áudio, desempenho e gameplay ainda precisam ser validados em aparelho físico. Consulte [docs/ANDROID_BUILD.md](docs/ANDROID_BUILD.md) e [docs/ANDROID_DEVICE_TRIAL.md](docs/ANDROID_DEVICE_TRIAL.md).

## Ícone

O ícone é um desenho original, gerado por uma ferramenta própria em Rust,
[`tools/icongen`](tools/icongen), sem dependências externas. Uma única descrição
vetorial produz o SVG, os PNGs, o `.ico` do Windows e os ícones adaptativos do Android:

```sh
cargo run --release -p aceris-icongen
```

Paleta, regras de uso e pendências: [`docs/IDENTIDADE_VISUAL.md`](docs/IDENTIDADE_VISUAL.md).


## Licença

O projeto passa a ser distribuído sob [GNU GPL-3.0-or-later](LICENSE), necessária para a integração de código derivado do Azahar. O aviso/licença MIT histórico está preservado em [LICENSE-MIT](LICENSE-MIT) para os componentes originalmente publicados sob MIT. Cada arquivo derivado mantém os avisos e a licença de sua origem; consulte o [registro de proveniência](docs/AZAHAR_PROVENANCE.md).
