# Regras vigentes de desenvolvimento — Aceris

> **Atualização do mantenedor — 04/12/2026.** Este documento substitui as políticas anteriores incompatíveis. As três regras abaixo são a referência normativa atual do projeto.

## 1. O emulador inteiro deve ser escrito em Rust

Toda implementação do emulador Aceris — núcleo, CPU, memória, GPU, DSP, serviços HLE, loaders, interface e frontends desktop/Android — deve ser escrita em Rust. APIs de sistema podem ser chamadas por FFI quando necessário, mas a lógica e a implementação do emulador permanecem em Rust.

## 2. É permitido reproduzir funcionalidades e fatos técnicos do Nintendo 3DS

É proibido copiar código-fonte de terceiros. Entretanto, podemos reproduzir no Aceris qualquer funcionalidade, operação, comportamento, protocolo, formato, registrador, constante, valor, sequência de comandos, limite ou regra técnica, desde que esteja relacionado ao Nintendo 3DS e seja implementado independentemente em Rust.

Isso inclui alcançar paridade funcional com recursos de outros emuladores: o objetivo é reproduzir o comportamento do console e oferecer as mesmas capacidades ao usuário, não reutilizar a implementação de outro projeto.

"Copiar uma função" significa implementar a mesma capacidade ou semântica observável, e não copiar seu corpo de código, tradução linha a linha ou fonte original.

## 3. Otimizações podem seguir as mesmas ideias, nunca o mesmo código

Podemos estudar e adotar a mesma estratégia geral de otimização de outro emulador — por exemplo, cache, batching, paralelismo, redução de alocações, caminhos rápidos, agendamento ou organização de trabalho — quando fizer sentido para o Aceris.

A implementação deve ser própria e em Rust. Não copiar o código da otimização nem reproduzir literalmente sua implementação. Medir o resultado no Aceris; não presumir que uma otimização de outro projeto terá o mesmo ganho aqui.

## Azahar como referência técnica principal

O [Azahar](https://github.com/azahar-emu/azahar) deve ser consultado sistematicamente ao completar funcionalidades do 3DS. Compare o que o Aceris já implementa com as capacidades, modos, opções, valores e comportamentos relevantes do Azahar. Use também documentação técnica do 3DS e testes próprios para distinguir fatos de hardware de escolhas específicas do emulador.

Ao registrar uma consulta, anote a revisão, o caminho consultado e a licença indicada no repositório/arquivo. A licença pode variar entre arquivos: a raiz do Azahar declara GPL-3.0, mas existem arquivos com cabeçalhos GPL-2.0. Essa informação serve para rastreabilidade; a regra do Aceris continua sendo não copiar código de terceiros.

Não trate uma opção exclusiva de frontend, driver ou conveniência do Azahar como comportamento obrigatório do hardware. Não marque um subsistema como compatível só por reproduzir a saída do Azahar: valide com contratos técnicos, testes de regressão e, quando disponível, hardware real.

## Evidência e honestidade técnica

Diferencie implementação parcial, teste sintético, integração guest-driven, execução em homebrew real e validação em hardware. Registre falhas e simplificações conhecidas. Não declare compilação, teste, desempenho ou compatibilidade que não tenham sido efetivamente verificados.

Carlos Costa é o mantenedor e pode atualizar estas regras. Qualquer orientação histórica conflitante nos documentos antigos não prevalece sobre este arquivo.
