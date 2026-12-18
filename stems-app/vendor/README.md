# Crate sostituiti (app-rs/Cargo.toml, [patch.crates-io])

- `mp3lame-encoder-stub`: stub senza LAME. stemd-core lo usa solo per esportare stem in MP3, che
  l'app non fa; il crate vero compila LAME con autotools, che rifiuta i percorsi con spazi.
- `symphonia-bundle-mp3` 0.5.5: copia del crate pubblicato con **una sola modifica** in
  `src/synthesis.rs`: niente taglio dei campioni a ±1. Il riferimento del progetto (ffmpeg in
  float, `deck_decode` di app/azm) lascia passare i campioni oltre il fondo scala; col taglio i
  master "caldi" differivano fino a −35 dB, senza differenza sono a −125 dB (solo arrotondamento).
  Per aggiornare: ricopiare la versione nuova e riapplicare la stessa modifica.
