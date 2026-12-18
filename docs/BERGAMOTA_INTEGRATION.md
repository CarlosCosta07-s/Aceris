# Integração de recursos nativos — Bergamota

**Repositório de referência:** https://github.com/ShiromiyaG/Bergamota  
**Snapshot consultado:** `21007338e0655b675ab116273e602ff7d37e28e6` (`master`, 10/11/2026)  
**Licença raiz:** MIT, copyright © 2026 ShiromiyaG. O repositório também identifica componentes traduzidos de Zakuro e 3dsrecomp, ambos com avisos MIT próprios (`LICENSE-zakuro` e `LICENSE-3dsrecomp`).

## O que o projeto é

Bergamota executa jogos recompilados para código nativo; não é um emulador 3DS tradicional. Seu runtime fornece serviços, kernel e um renderer PICA200 em Vulkan. Por isso, seus módulos de execução e de sistema não são substitutos diretos do núcleo Aceris.

## Avaliação de componentes

| Área | Arquivos de referência | Uso possível no Aceris | Decisão |
|---|---|---|---|
| Android Storage Access Framework | `launcher/android.cpp`, `android/app/src/main/java/org/bergamota/PortActivity.java` | Seleção de arquivos por URI `content://`, persistência de permissão e abertura via descritor nativo. É uma melhoria concreta para o Aceris, que atualmente depende do acesso a pastas e não oferece SAF para selecionar jogos diretamente. | Adaptar o fluxo Android ao ciclo de vida NativeActivity/JNI do Aceris; não copiar as chamadas SDL JNI de Bergamota literalmente. |
| Janela, entrada e interface PC | `frontend/player.cpp`, `frontend/touch.cpp` e componentes `frontend/` | Referência para organização de janela SDL3, controles e sobreposição de entrada. | Não trazer SDL3/ImGui como uma segunda pilha: o Aceris já tem frontend desktop, gamepad e áudio próprios. Reavaliar somente diante de uma lacuna medida. |
| Renderização PICA em Vulkan | `src/vk/`, documentação `docs/vulkan-renderer.md` | Referência complementar para traduzir o comportamento PICA em pipelines nativos, comparar tratamento de shaders, texturas e recursos GPU. | Estudar algoritmos e contratos por arquivo. O renderer depende do runtime Bergamota e de sua estrutura Vulkan; não importar a pasta inteira para dentro do wgpu. |
| Áudio | `src/audio.cpp`, `src/aac.cpp` | Referência sobre execução nativa e mixer do runtime. | Não substituir o DSP Aceris sem comparação de semântica: o mixer Bergamota pertence a um runtime de recompilação, não ao pipeline completo de serviços do 3DS. |

## Regras de proveniência

A licença raiz MIT exige preservar o aviso de copyright e a licença em cópias ou partes substanciais. Antes de importar código, verificar o cabeçalho do arquivo e se ele contém código traduzido de Zakuro ou 3dsrecomp; quando for o caso, preservar também o aviso MIT correspondente.

**Nenhum código Bergamota foi copiado nesta revisão.** Este documento registra a avaliação técnica e a seleção de uma futura integração SAF. Quando a primeira adaptação for feita, registrar os caminhos upstream exatos, o SHA, os avisos aplicáveis e os testes no mesmo commit.
