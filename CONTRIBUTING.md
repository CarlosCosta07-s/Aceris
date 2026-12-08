# Contribuindo com o Aceris

## Regras vigentes

1. Todo o código de produto deve ser Rust.
2. O mantenedor autorizou a transposição/adaptação de código do Azahar para Rust.
3. Toda parte derivada deve ser explicitamente identificada no próprio arquivo e em `docs/AZAHAR_PROVENANCE.md`.
4. Verificar a licença do arquivo-fonte específico antes de portar. A licença raiz do Azahar é GPL-3.0, mas arquivos e dependências podem ter licenças distintas.
5. Preservar avisos de copyright e cumprir as condições da licença de origem. Não remover cabeçalhos nem atribuições.
6. Não substituir código Aceris funcional sem comparar comportamento, testes e custo de integração.

## Processo obrigatório para cada transposição

- Registrar URL, caminho e commit exato do arquivo de origem.
- Ler o arquivo completo e seus cabeçalhos de licença.
- Mapear dependências, tipos, invariantes e contratos.
- Portar um componente pequeno para Rust e adaptar interfaces ao Aceris.
- Marcar o arquivo/bloco com `DERIVED FROM AZAHAR` e explicar as alterações.
- Atualizar `docs/AZAHAR_PROVENANCE.md` na mesma alteração.
- Criar testes Aceris para resultados, erros e casos-limite.
- Executar, quando aplicável:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

- Atualizar o roadmap somente com o que foi efetivamente integrado e verificado.

## Classificação de origem

- `AZAHAR-DERIVED`: código transcrito/adaptado do Azahar.
- `INDEPENDENT`: implementação escrita independentemente, ainda que tenha consultado documentação ou observado comportamento do Azahar.
- `THIRD-PARTY`: dependência externa, com licença própria registrada.

Não usar a expressão “trazido do Azahar” para uma implementação independente. Não omitir a origem de código derivado.
