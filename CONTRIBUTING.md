# Contribuindo com o Aceris

## Regras vigentes

1. O Aceris aceita múltiplas linguagens. A exigência anterior de 100% Rust foi revogada em 17/12/2026.
2. O código Rust já existente deve ser preservado. Não migrar módulos apenas por preferência de linguagem; propostas de migração devem demonstrar benefício técnico e definir uma transição segura.
3. Novos componentes podem usar Rust, C, C++, C#, Java, Kotlin ou outra linguagem adequada aos requisitos do subsistema e da plataforma.
4. Definir interfaces explícitas entre componentes, documentando ABI/API, ownership, memória, erros, concorrência e ciclo de vida. Testar chamadas e dados nas duas direções quando aplicável.
5. O mantenedor autorizou estudar, transcrever e adaptar código do Azahar para a linguagem mais adequada, respeitando a licença e a proveniência de cada arquivo.
6. Toda parte derivada deve ser identificada no próprio arquivo e em `docs/AZAHAR_PROVENANCE.md`.
7. Verificar a licença do arquivo-fonte específico antes de portar. Preservar avisos de copyright e cumprir as condições da licença de origem.
8. Não substituir código Aceris funcional sem comparar comportamento, testes e custo de integração.

## Processo para cada novo componente ou transposição

- Definir o subsistema, as plataformas de destino e o contrato com os módulos existentes.
- Escolher a linguagem e as bibliotecas com base em requisitos técnicos, não apenas preferência.
- Registrar as dependências, a licença e os requisitos para reproduzir o build.
- Para código de terceiros, ler o arquivo completo e seus cabeçalhos de licença; registrar URL, caminho e commit exato da origem.
- Marcar a parte derivada com comentário/cabeçalho apropriado à linguagem e atualizar `docs/AZAHAR_PROVENANCE.md`.
- Criar testes do comportamento, casos-limite e fronteiras entre linguagens.
- Adicionar ao CI os compiladores, toolchains, SDKs, linters e testes necessários ao componente.
- Executar todas as verificações afetadas. Para alterações Rust, quando aplicável:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- Atualizar arquitetura e roadmap somente com o que foi efetivamente integrado e verificado.

## Classificação de origem

- `AZAHAR-DERIVED`: código transcrito/adaptado do Azahar.
- `INDEPENDENT`: implementação escrita independentemente, ainda que tenha consultado documentação ou observado comportamento do Azahar.
- `THIRD-PARTY`: dependência ou componente externo, com licença própria registrada.

Não usar a expressão “trazido do Azahar” para uma implementação independente. Não omitir a origem de código derivado.

## Branch de desenvolvimento

O desenvolvimento ocorre diretamente na branch existente `main`; não criar branches.
