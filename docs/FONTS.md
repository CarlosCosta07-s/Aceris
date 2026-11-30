# Tipografia do Aceris

O frontend compartilhado do Aceris usa arquivos locais e não baixa fontes durante a execução. Isso mantém a interface disponível offline e evita chamadas de rede ao abrir o emulador.

## Fontes disponíveis

- **Inter** — fonte variável incorporada em `crates/aceris-core/assets/fonts/InterVariable.ttf` e usada como padrão da interface. Foi projetada para interfaces de tela. O código a rasteriza com `fontdue`.
- **Aceris Pixel** — família bitmap original do projeto, mantida como alternativa compacta e retrô.

A seleção é compartilhada entre desktop e Android e fica em Personalização. A implementação atual oferece essas duas famílias; famílias adicionais exigem que seus arquivos, metadados e licenças sejam versionados no repositório.

## Origem e licença de Inter

Inter é um projeto open source de Rasmus Andersson e The Inter Project Authors:

- Projeto oficial: https://github.com/rsms/inter
- Página oficial de download: https://rsms.me/inter/download/
- Licença: SIL Open Font License 1.1, incluída neste diretório como `LICENSE.txt`.

O arquivo de licença acompanha a fonte incorporada. A fonte não foi alterada neste trabalho.

## Política offline

O Aceris não carrega fontes de Google Fonts ou outros serviços pela rede no momento da inicialização. A fonte incorporada é usada localmente e a alternativa Aceris Pixel continua disponível sem conexão.
