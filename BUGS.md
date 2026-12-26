# Bugs conhecidos

> Lista de bugs identificados que **precisam ser atacados**, mas ainda **não**
> foram corrigidos. Ao pegar um item, mova-o para "Em progresso" ou remova-o
> quando resolvido (referenciando o PR que fechou). Ao descobrir um bug novo,
> adicione aqui.
>
> _Última atualização: 2026-12-19_

## Abertos

_(nenhum)_

## Em progresso

_(vazio)_

## Resolvidos

- **Link caía com erro ao entrar na sala de troca no Ruby/Sapphire** (core,
  todas as plataformas) — PR da 0.82.3. Aparecia como "Link error" no
  Sapphire ligado ao Emerald, mas Sapphire↔Sapphire também caía. O
  `VBlankIntrWait` da BIOS HLE acordava em qualquer IRQ; com o cabo ligado há
  ~9 IRQs seriais por frame, o laço principal do R/S rodava várias vezes por
  frame e a fila de envio do jogo (50 comandos) estourava. O Emerald espera o
  VBlank por conta própria e escapava. Agora `IntrWait`/`VBlankIntrWait` só
  voltam quando o handler do jogo marca a IRQ pedida, como na BIOS real.
- **Controle movia todas as instâncias abertas** (desktop) — PR da 0.82.2. O
  gilrs lê o controle direto do sistema, com ou sem foco na janela, e cada
  instância aplicava os botões ao seu jogo. Agora só a janela em foco escuta o
  controle (no jogo e ao remapear botões), como já era com o teclado.
- **Fast-forward do Android voltava pra 1× sozinho** (switch ligado) — PR da
  0.78.2. O orçamento de tempo do FF (#92) estima o custo de um frame extra só
  quando um extra roda. Um frame lento isolado (aquecimento, GC) deixava a
  estimativa acima do orçamento; aí nenhum extra rodava e ela nunca mais era
  medida, então o FF morria depois de ~1 min. A caça não sentia (outro
  caminho). Agora, barrada, a estimativa decai até um extra caber e ser
  medido de novo.
- **Linha "amassando" a imagem ao rolar na vertical** (core, todas as
  plataformas) — PR da 0.77.7. O `run_frame` rodava 280896 ciclos soltos e
  descartava a sobra da última instrução; desde o timing real das instruções
  (#98) essa sobra passou a existir e a fronteira do frame escorregava ~1
  linha a cada ~600 frames pra dentro da tela. A imagem entregue virava metade
  frame novo, metade velho, e ao rolar aparecia a costura. Agora o frame fecha
  sempre na entrada do VBlank (linha 160), inclusive no link (master).
- **Caça selvagem saía andando em quadrado** (WildSpin) — PR da 0.77.6. Depois
  de uma fuga, o 1º toque às vezes era a direção que o personagem já
  encarava: o giro adivinhava essa direção pela ordem do ciclo, e os toques
  seguem durante a transição pra batalha, então o palpite errava ~1 em 4.
  Tocar a direção encarada dá um passo, e como o passo (16 frames) é múltiplo
  da janela do giro (4), os toques seguintes caíam sempre no fim do passo:
  ele andava ►▲◄▼ pela grama até um toque escapar. Agora o perfil tem o
  `facingDirection` do jogador (`player_facing`, conferido em E/R/S/FR/LG) e o
  giro nunca toca a direção encarada. Repro sem interface no Emerald: andava
  na 3ª tentativa; com o fix, 30 tentativas sem sair do tile.
- **Velocidade da caça não acelerava** (desktop, Shiny Hunter) — #96. A caça
  rodava N frames por atualização de tela; com a janela a 144 Hz (#94) o "1×"
  já dava ~144 fps e a Máxima (limitada pela CPU, ~170 fps) quase não se
  distinguia dele. Agora as velocidades seguem o pacer: 1× = 60 fps, N× = N
  vezes isso, Máxima = o orçamento da atualização.
- **Inicial do FR/LG ia pra tela de apelido** (StaticGift) — #95. A correção do
  Beldum (#77) fotografava o time quando ele aparecia na RAM; no inicial o save
  tem o time vazio, então o 1º Pokémon a aparecer era o próprio inicial,
  marcado como "já estava aí". A caça nunca o achava e o A-mash seguia até o
  apelido. Agora os slots ocupados vêm do tamanho do time gravado no save
  (`SaveBlock1.playerPartyCount`), conferido nos saves reais de E/R/FR/LG.

- **Desktop preso em 48 Hz num monitor de 144 Hz** (pacing) — #79. Anotado
  como "~130 de 144", mas o trace mostrou o app preso em 1 atualização a cada
  3 vsyncs: um vsync perdido fazia o pacer rodar 2 frames na atualização
  seguinte (~10 ms), que perdia também. Agora o monitor rápido roda 1 frame
  por atualização e paga o atraso nas vazias, o período do vsync vem de um
  percentil baixo dos intervalos recentes, e o upscale/envio da textura é
  pulado sem frame novo. Medido: 142–145 atualizações/s.

- **BLUR de cabeça pra baixo** (multipass, desktop e Android) — #78. Os passes
  em FBO usavam o quad da tela (v=0 no topo), mas a linha 0 de um FBO fica
  embaixo: cada passe intermediário invertia a imagem. O BLUR (1 intermediário)
  saía invertido; o ScaleFX (4) saía em pé por sorte, mas o passe 2 lia as
  saídas dos passes 0 e 1 desalinhadas. Agora os passes em FBO usam um quad com
  v invertido.

- **Beldum batizado de `AAAAAAA`** (StaticGift) — #77. Acontecia com o **time
  cheio**: o presente ia pro PC, a caça (que procura no time) nunca o via e o
  A-mash seguia até a tela de apelido. Agora a caça fotografa o time quando o
  save carrega e para com aviso se estiver cheio; e o presente só conta num
  slot que estava vazio.

- **Rotação com upscale/shader ligado → tela preta** (Android) — #75. A rotação
  recria o contexto GL e o `texFactor` antigo sobrevivia: o frame ampliado era
  enviado a uma textura 240×160 e o GL descartava.
- **Shiny Hunter abre a bag em vez de fugir** (selvagem) — #75. A fuga às cegas
  (B ▼ ► A) perdia o ▼ quando o menu ativava no meio, e o ► levava pra BAG. Agora
  o A só sai com o cursor do menu (`gActionSelectionCursor`) em CORRER.
- **Sprite "?" no Shiny Hunter do Android** (selvagem) — #75. O sprite era
  buscado uma vez pela espécie do alvo (0 = qualquer); agora acompanha a espécie
  do último encontro, como no desktop.
