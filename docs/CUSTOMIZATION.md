# Personalização da interface

O Aceris mantém a mesma interface compartilhada entre desktop e Android. As opções visuais são salvas nas preferências locais do launcher.

## Idioma

Em **Configurações → Personalização → Idioma**, alterne entre Português (Brasil), English e Español. Os IDs persistidos são `pt-BR`, `en` e `es`.

## Temas

A interface oferece oito paletas: Aceris Original, Midnight, Ocean, Forest, Graphite, Sunset, Aurora e OLED. O tema muda superfícies, cartões, bordas e estados de seleção sem substituir a identidade visual original do Aceris.

## Tipografia

As opções são Inter (padrão), Atkinson Hyperlegible e Aceris Pixel. Atkinson Hyperlegible Next é distribuída sob a licença SIL Open Font License 1.1; o texto integral da licença acompanha o arquivo em `crates/aceris-core/assets/fonts/AtkinsonHyperlegibleNext-OFL.txt`.

## Movimento e papel de parede

A opção **Movimento** controla os detalhes animados do fundo do launcher. **Papel de parede** permite usar o degradê Aceris ou desativar o papel de parede.

Em **Configurações → Personalização → Fundo personalizado**, selecione uma pasta contendo um ou mais quadros `.rgba`:

- Cada quadro deve ser RGBA8, com 400 × 480 pixels (768.000 bytes).
- Os arquivos são ordenados pelo nome. Use nomes numerados, por exemplo `frame_000.rgba`, `frame_001.rgba` e assim por diante.
- Uma única imagem na pasta funciona como papel de parede estático.
- Duas ou mais imagens formam uma sequência animada em loop.
- O Android reproduz a sequência a 24 quadros por segundo e aceita até 60 quadros por pasta para manter o consumo de memória previsível. O carregador desktop aceita taxas entre 1 e 60 quadros por segundo e até 120 quadros por pasta.

A pasta escolhida é salva nas preferências. Os quadros continuam no local original e não são copiados para o repositório nem incorporados ao executável. Remova ou mova a pasta e o Aceris avisará que o papel de parede salvo não está disponível, usando o fundo do tema como alternativa.

## Capas de jogos

O launcher prioriza a arte SMDH presente no arquivo do jogo ou uma capa fornecida pelo usuário. Quando não há arte disponível, ele usa uma composição geométrica original. Nenhuma capa proprietária é baixada automaticamente.
