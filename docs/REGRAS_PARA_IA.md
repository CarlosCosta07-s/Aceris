# Regras vigentes de desenvolvimento — Aceris

> Atualização do mantenedor — 17/12/2026. A exigência de 100% Rust foi revogada. O código existente em Rust será mantido; novos componentes podem usar outras linguagens. A linguagem deve ser escolhida por subsistema e justificada tecnicamente.

## 1. Desenvolvimento multilíngue

O Aceris não exige mais que todo o produto seja implementado em Rust. Novas funcionalidades e subsistemas podem ser escritos em C, C++, C#, Java, Kotlin ou outra linguagem adequada ao trabalho.

O código que já existe em Rust deve permanecer em Rust. Não reescrever módulos existentes apenas para mudar sua linguagem; alterações ou migrações pontuais exigem benefício técnico claro e devem preservar o comportamento já validado.

A escolha deve considerar desempenho, portabilidade, APIs nativas, bibliotecas maduras, ferramentas, segurança de memória, experiência de desenvolvimento e custo de manutenção. Não existe uma linguagem obrigatória para todos os subsistemas.

Componentes de linguagens diferentes precisam de fronteiras explícitas e estáveis. Escolher a integração apropriada — por exemplo, FFI/ABI, JNI, bindings, IPC ou uma API interna — e documentar ownership, layouts, erros, concorrência, alocação/liberação de memória e ciclo de vida. Evitar cópias desnecessárias e não esconder falhas de integração.

## 2. Uso de código do Azahar e de outras referências

O mantenedor autoriza estudar, transcrever, adaptar e portar código-fonte do [Azahar](https://github.com/azahar-emu/azahar) para a linguagem mais adequada ao componente que está sendo desenvolvido. A transposição deve ocorrer em partes pequenas, integráveis e testáveis. Não copiar um subsistema inteiro sem compreender dependências, contratos e diferenças de arquitetura.

O código derivado deve manter os avisos de copyright/licença aplicáveis e cumprir a licença do arquivo de origem. Para código do Azahar sob GPL-3.0-or-later, cumprir os termos correspondentes. Antes de cada transposição, verificar o cabeçalho e a licença específica do arquivo: a licença da raiz do projeto não substitui a auditoria de arquivos de terceiros ou componentes com licenças diferentes.

## 3. Identificação obrigatória de código derivado

Toda parte trazida de outro projeto deve ser identificável sem ambiguidade:

- Usar no arquivo de destino um cabeçalho ou comentário apropriado à linguagem, com projeto e caminho de origem, revisão/commit, licença do arquivo, data da transposição e resumo das alterações.
- Registrar em `docs/AZAHAR_PROVENANCE.md` o caminho no Aceris, caminho de origem, commit, licença, linguagem usada no Aceris, tipo de transposição (literal/adaptada/reimplementação), testes e estado.
- Se uma função, módulo ou algoritmo for parcialmente derivado, marcar o bloco exato. Não atribuir origem externa ao arquivo inteiro quando apenas uma parte tiver sido derivada.
- Não remover avisos originais de copyright, autoria ou licença.
- Código escrito independentemente, mesmo quando inspirado por Azahar, deve ser classificado como `INDEPENDENT`, não como código transcrito.

É proibido afirmar que código veio de outro projeto sem evidência de origem; também é proibido omitir a origem de código efetivamente derivado.

## 4. Estratégia de implementação e integração

Priorizar os componentes que resolvam lacunas reais do Aceris. Para cada novo subsistema:

1. Definir o problema, os requisitos de PC e Android e os contratos com os módulos existentes.
2. Comparar as linguagens e bibliotecas adequadas; registrar a justificativa da escolha.
3. Mapear dependências, licença, ABI/API, ownership, concorrência e ciclo de vida.
4. Implementar em etapas pequenas, integrando sem reescrever o código Rust já funcional.
5. Criar testes unitários, testes de fronteira entre linguagens e testes de integração.
6. Executar build e testes nos alvos afetados e adicionar as verificações necessárias à CI.
7. Atualizar a proveniência, a arquitetura e o roadmap quando aplicável.

Preservar implementações Aceris que já funcionem, substituindo-as apenas quando houver benefício demonstrado e uma migração controlada.

## 5. Validação e honestidade

Diferenciar código original, código derivado, adaptação, implementação independente, stub, teste sintético, execução guest-driven, homebrew real e validação em hardware. Não marcar uma tarefa como concluída apenas porque o código compila ou foi portado. Registrar exatamente quais comandos, plataformas e testes foram executados. Não declarar compatibilidade comercial ou desempenho sem evidência.

## 6. Branch de desenvolvimento e conteúdo do repositório

Todo o trabalho continua diretamente na branch existente `main`; não criar branches. Não adicionar ROMs, jogos, firmware, chaves ou conteúdo protegido ao repositório ou à CI.

Carlos Costa é o mantenedor e pode atualizar estas regras.
