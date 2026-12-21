<p align="center">
  <img src="assets/icon/png/aceris-256.png" alt="Ícone do Aceris" width="160">
</p>

<h1 align="center">Aceris</h1>

<p align="center">
  Emulador experimental de Nintendo 3DS para PC e Android.
</p>

<p align="center">
  <a href="https://github.com/CarlosCosta07-s/Aceris/releases">Versões</a>
  ·
  <a href="https://github.com/CarlosCosta07-s/Aceris/issues">Ajuda e problemas</a>
  ·
  <a href="LICENSE">Licença</a>
</p>

> **Estado atual:** Aceris ainda é um projeto experimental. Não há uma versão estável publicada, a compatibilidade com jogos comerciais não foi confirmada e o aplicativo Android ainda não passou por validação em aparelhos físicos.

## Sobre o Aceris

Aceris é um emulador de Nintendo 3DS pensado para computadores e dispositivos Android. Seu objetivo é oferecer uma experiência simples de navegar, organizar e executar jogos, mantendo a característica das duas telas do console.

A interface reúne biblioteca de jogos e homebrew, favoritos, títulos recentes e configurações em um só lugar. Durante a execução, as telas superior e inferior podem ser organizadas de diferentes maneiras para se adaptar à tela do dispositivo.

## Recursos disponíveis

- **Biblioteca de jogos:** reúne títulos e aplicações homebrew encontrados nas pastas selecionadas.
- **Organização pessoal:** páginas de Jogos, Homebrew, Favoritos e Recentes, com pesquisa, filtros por formato e opções de visualização em grade ou lista.
- **Duas telas:** apresenta os LCDs superior e inferior e oferece seis layouts: lado a lado, vertical, tela superior ampliada, tela inferior ampliada, somente tela superior e somente tela inferior.
- **Controles:** entrada por teclado e mouse no PC, suporte básico a gamepads e controles de toque no Android.
- **Personalização:** ajustes de biblioteca, layout das telas, zona morta dos analógicos e controles virtuais no Android.
- **Capturas de tela:** permite salvar uma imagem da composição atual das telas durante a partida.

A disponibilidade de cada recurso pode variar conforme a plataforma e o título executado. Alguns recursos de entrada, apresentação e áudio ainda precisam de validação em hardware real.

## Plataformas

| Plataforma | Situação |
|---|---|
| Windows | Frontend para PC disponível; validação com jogos e hardware variados ainda pendente. |
| Linux | Frontend para PC disponível; validação com jogos e hardware variados ainda pendente. |
| macOS | Frontend para PC disponível; validação com jogos e hardware variados ainda pendente. |
| Android ARM64 | Existe compilação de teste; instalação, controles, áudio e desempenho ainda não foram confirmados em aparelho físico. |

## Compatibilidade

O Aceris reconhece arquivos nos formatos `.3DS`, `.CCI`, `.CIA` e `.3DSX`, mas reconhecer um arquivo não significa que ele será executado corretamente.

O carregamento de cada formato depende das características e da proteção do conteúdo. Arquivos CIA podem ser iniciados diretamente quando atendem às condições suportadas pelo emulador; isso não significa instalação permanente, gerenciamento de atualizações ou suporte geral a jogos criptografados.

Até o momento, não há compatibilidade confirmada com uma biblioteca de jogos comerciais. Um título homebrew demonstrou execução básica em um teste controlado, mas isso ainda não representa desempenho adequado para jogar normalmente.

## Compilar o núcleo nativo

As sessões de jogo usam o núcleo nativo construído a partir do código Azahar-RF fixado em `vendor/azahar-rf`. As implementações próprias do Aceris continuam dentro do único pacote Rust `aceris-core`, e o aplicativo usa a interface `System` desse pacote.

Depois de clonar o repositório, inicialize o submódulo e compile a biblioteca nativa antes de executar jogos no frontend desktop:

```sh
git submodule update --init --recursive
tools/build-azahar-rf-libretro.sh --host
```

No Windows, execute o script em Git Bash com CMake e Visual Studio Build Tools instalados. A biblioteca pode ser indicada explicitamente por `ACERIS_AZAHAR_LIBRARY`. O Android compila e empacota sua biblioteca ARM64 pelo workflow do APK.

## Como obter o Aceris

Ainda não há pacote estável para download. Quando uma versão pública estiver pronta, ela será publicada na página de [Releases](https://github.com/CarlosCosta07-s/Aceris/releases).

## Arquivos e responsabilidade do usuário

O Aceris não distribui jogos, firmware, chaves criptográficas ou outros arquivos protegidos do console. Utilize somente cópias e dados obtidos legalmente e que você tenha direito de usar. Arquivos pessoais de jogos e sistema não devem ser enviados para este repositório, para as issues ou para os releases.

## Licença

O Aceris é distribuído sob a licença [GNU GPL-3.0-or-later](LICENSE). Alguns componentes preservam avisos e condições de licenças anteriores ou de suas dependências; consulte os arquivos de licença incluídos no repositório.
