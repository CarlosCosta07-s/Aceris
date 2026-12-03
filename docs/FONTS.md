# Tipografia do Aceris

O frontend compartilhado do Aceris usa arquivos locais e não baixa fontes durante a execução. Isso mantém a interface disponível offline e evita chamadas de rede ao abrir o emulador.

## Fontes disponíveis

- **Inter** — fonte variável incorporada em `crates/aceris-core/assets/fonts/InterVariable.ttf` e usada como padrão da interface. Foi projetada para interfaces de tela. O código a rasteriza com `fontdue`.
- **Atkinson Hyperlegible Next** — família variável incorporada em `crates/aceris-core/assets/fonts/AtkinsonHyperlegibleNext[wght].ttf`, disponível como alternativa de alta legibilidade. A licença SIL Open Font License 1.1 está em `AtkinsonHyperlegibleNext-OFL.txt`.
- **Aceris Pixel** — família bitmap original do projeto, mantida como alternativa compacta e retrô.

A seleção é compartilhada entre desktop e Android e fica em Personalização. Todas as famílias são empacotadas localmente e funcionam sem conexão; famílias adicionais exigem que seus arquivos, metadados e licenças sejam versionados no repositório.

## Origem e licença de Inter

Inter é um projeto open source de Rasmus Andersson e The Inter Project Authors:

- Projeto oficial: https://github.com/rsms/inter
- Página oficial de download: https://rsms.me/inter/download/
- Licença: SIL Open Font License 1.1, incluída neste diretório como `LICENSE.txt`.

O arquivo de licença acompanha a fonte incorporada. A fonte não foi alterada neste trabalho.

## Política offline

O Aceris não carrega fontes de Google Fonts ou outros serviços pela rede no momento da inicialização. Atkinson Hyperlegible Next foi obtida do repositório oficial Google Fonts e incorporada ao projeto com sua licença; nenhuma requisição de rede é feita ao abrir o emulador.

## Third-party code: AAC decoding

The DSP binary pipe decodes AAC-LC through the `symphonia` crates
(`symphonia-codec-aac`, MPL-2.0), used unmodified as a normal Cargo
dependency. No GPL code (Azahar/Citra) is included; the pipe message layout
and the DSP mixer/filter behaviour were implemented from documented facts.
