# Regras vigentes de desenvolvimento — Aceris

> Atualização do mantenedor — 08/12/2026. Azahar passa a ser a fonte principal de código de referência e de transposição, mantendo Rust como linguagem obrigatória do produto.

## 1. Rust obrigatório

Toda lógica incorporada ao Aceris — inclusive código derivado/transcrito de outros projetos — deve ser implementada em Rust. Não adicionar C, C++, C#, Java ou Kotlin como implementação do emulador. FFI só pode ser usada para chamar APIs nativas quando necessário; a lógica do emulador permanece Rust.

## 2. Uso de código do Azahar autorizado

O mantenedor autorizou expressamente estudar, transcrever, adaptar e portar para Rust código-fonte do [Azahar](https://github.com/azahar-emu/azahar), para completar subsistemas ausentes ou incompletos do Aceris. A transposição deve ser feita por partes pequenas, compiláveis e testáveis. Não copiar um subsistema inteiro sem entender dependências, contratos e diferenças de arquitetura.

O código derivado deve manter os avisos de copyright/licença aplicáveis e cumprir a GPL-3.0-or-later quando a origem estiver sob essa licença. Antes de cada transposição, verificar o cabeçalho e a licença específica do arquivo de origem: a licença da raiz do Azahar não substitui a auditoria de arquivos de terceiros ou componentes com licenças diferentes.

## 3. Identificação obrigatória de toda parte derivada

Toda parte trazida do Azahar deve ser identificável sem ambiguidade:

- Cabeçalho no arquivo Rust: `// DERIVED FROM AZAHAR`, caminho original, revisão/commit de origem, licença do arquivo, data da transposição e resumo das alterações.
- Registro em `docs/AZAHAR_PROVENANCE.md`, com caminho Aceris, caminho Azahar, commit de origem, licença, tipo de transposição (literal/adaptada/reimplementação), testes e estado.
- Se uma função, módulo ou algoritmo for parcialmente derivado, marcar o bloco exato com comentários de início/fim. Não marcar arquivos inteiros quando só uma parte tiver origem externa.
- Não remover avisos originais de copyright, autoria ou licença.
- Código escrito independentemente, mesmo quando inspirado por Azahar, deve ser classificado como `independent` e não como código transcrito.

É proibido afirmar que código veio do Azahar sem evidência de origem; também é proibido omitir a origem de código efetivamente derivado.

## 4. Estratégia de portabilidade

Priorizar os componentes Azahar que resolvam lacunas reais no Aceris. Para cada componente: (1) mapear dependências e contratos; (2) auditar licença; (3) portar para Rust; (4) integrar à arquitetura existente; (5) criar testes de equivalência/regressão; (6) executar build e testes; (7) atualizar o ledger e roadmap. Preservar implementações Aceris que já funcionem, substituindo-as apenas quando houver benefício demonstrado.

## 5. Validação e honestidade

Diferenciar código transcrito, código adaptado, código independente, stub, teste sintético, execução guest-driven, homebrew real e validação em hardware. Nunca marcar uma tarefa como concluída apenas por portar código. Registrar exatamente quais comandos/testes foram executados e seus resultados. Não declarar compatibilidade comercial ou desempenho sem evidência.

Carlos Costa é o mantenedor e pode atualizar estas regras.
