# Contribuindo com o Aceris

## Regras vigentes

Antes de contribuir, leia [Regras vigentes de desenvolvimento](docs/REGRAS_PARA_IA.md). A política atual é composta por três princípios:

1. Todo o emulador deve ser implementado em Rust.
2. Não copiar código de terceiros. É permitido reproduzir funcionalidades, semânticas, comportamentos e valores técnicos relacionados ao Nintendo 3DS, implementando-os independentemente.
3. É permitido adotar ideias e padrões de otimização de outros projetos, mas o código da otimização deve ser próprio.

O Azahar é a principal referência técnica para identificar funcionalidades, modos, opções, valores e comportamentos do Nintendo 3DS que ainda faltam no Aceris. Consulte também documentação técnica do console e mantenha os resultados de cada implementação verificáveis.

## Pesquisa e implementação

- Compare a funcionalidade existente no Aceris com o comportamento relevante do Azahar.
- Verifique a licença do repositório e os cabeçalhos dos arquivos consultados para manter rastreabilidade. A licença pode variar entre arquivos.
- Reproduza a capacidade ou o comportamento do 3DS em Rust; não copie código-fonte, não traduza linha a linha e não porte corpos de função.
- Para otimizações, identifique a ideia geral, avalie se ela se aplica ao Aceris, escreva uma implementação Rust independente e meça o efeito.
- Prefira testes próprios que verifiquem resultados e casos-limite do hardware. Separe fatos documentados, hipóteses, resultados sintéticos e observações em hardware.
- Registre limitações que permaneçam depois da implementação.

## Verificação recomendada

Quando aplicável, execute:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Informe exatamente quais verificações foram executadas e seus resultados. O README e o roadmap devem refletir o estado observado, sem anunciar compatibilidade não demonstrada.
