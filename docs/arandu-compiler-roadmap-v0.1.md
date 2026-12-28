# Arandu — Roadmap mestre

**Revisão:** 2026-12-02. **Base publicada:** 0.3.1.
**Próximo marco de produto:** 0.4.0 — otimização AMIR cooperativa (`OPT.1–7`), observabilidade/oráculo (`RFC 0025`), metadados LLVM (`RFC 0031`) e emissor C estruturado (`RFC 0018`).

Esta é a única fila permanente do projeto. Contratos descrevem comportamento
implementado; RFCs descrevem propostas e seus recortes; relatórios de release
preservam evidência de uma versão. O sufixo `v0.1` no nome deste arquivo é
histórico: seu conteúdo acompanha todas as versões do projeto.

## Como ler estados e versões

Há três dimensões independentes:

| Dimensão | Valores e significado |
| --- | --- |
| Maturidade | `gold`: escopo delimitado, publicado e exercitado pelo gate correspondente, sem bloqueador conhecido nesse escopo; `done`: implementação existente com obrigação de produto/prova pendente; `partial`: parte útil existe; `experimental`: disponível sem promessa de suporte completo; `planned`: ainda sem implementação do recorte |
| Governança | `Draft`/`Planned`: proposta ou investigação; `Accepted`: decisão aprovada; `Implemented`: recorte declarado implementado; `Frozen-R0`: baseline congelada; `Superseded`/`Rejected`: encerrada como proposta |
| Publicação | preparada, candidata, publicada ou reprovada; a tag e o gate de fonte não substituem instalação do arquivo público |

Uma RFC `Draft` pode ter partes implementadas: isso não aprova suas partes
restantes. `Implemented` vale para o recorte explicitado, não para toda expansão
mencionada em “futuro”. `in progress`, `[→]` e `[/]` de registros antigos são
substituídos aqui por `partial` acompanhado da lacuna concreta.

`0.N.0` identifica a entrada de um marco de produto; `0.N.x` comporta correções,
consolidação e incrementos compatíveis com seu contrato. As etapas abaixo
ordenam dependências, não reservam um número de patch para cada tarefa. Uma
correção urgente na 0.1.x não exige aguardar a 0.2, nem exige lançar 0.1.11
apenas para iniciar a próxima campanha. Não há datas prometidas: os gates
controlam a promoção. A partir da 0.4, a alocação por série é planejamento
revisável; propostas dependem de aceitação e evidência antes de virar escopo.

## Base entregue e evidência

| Área / IDs históricos | Estado atual | Escopo entregue e limites |
| --- | --- | --- |
| Frontend: lexer, parser, resolve, tipos, TYP.3.1/.2 | `done` | CST Rowan canônico → AST → resolução → tipagem bidirecional; inteiros padrão fixos de 32 bits e `isize`/`usize` por alvo (RFC 0023); APIs internas não são ABI pública |
| HIR/AMIR: INF2.1, F1, A5, A9, M1/M2 | `done` | pools/IDs, statements densos, CFG/SSA, definite-init e ownership por worklist; promoções de backing agregado têm exclusões próprias |
| Incrementalidade: A1, A10, PERF.5 | `done` | Salsa em `arandu_query`, queries por item, cutoff de exports, locais de corpo relativos ao item (RFC 0042 §8.13, `BodyLocalPlacement`, `runtime_unit == 1` ao adicionar `let` privado), CAS global de CGUs (`CACHE.1–4`, RFC 0019, `CompilerArtifactKind::CguObject = 5`, `cas-inspect`/`cas-prune`), IDs de arquivo monotônicos, `DocumentId` geracional e revisão de snapshots; CLI batch recria a DB |
| A6/A7/A11 | `done` no recorte atual | lexer/categorização e caminhos SIMD existentes, tokens/internamento; nenhuma promessa geral de parsing branchless ou ganho em todo alvo |
| A8 / execução concorrente | `partial` | workers LSP limitados, cancelamento/prioridade, CGUs paralelos e otimização AMIR paralela determinística por chunk de funções (com remap de `AmirLiteralPool` e merge ordenado de stats/remarks); scheduler universal lock-free/NUMA/affinity não é garantia atual |
| BC, C_FB, Wasm, LLVM | `done` nos recortes atuais | JIT/AOT Cranelift (mais emissor direto ELF64 x86-64 zero-linker `LinkerKind::DirectElf` para objetos puros), emissor C (`--c-style=flat|pretty` com Beyond Relooper, RFC 0018), core-Wasm e backend textual LLVM IR opt-in com metadados `noalias`/`memory` (RFC 0031) implementado na `0.4.0-dev`; empacotamento LLVM multiplataforma, eBPF e SPIR-V não estão implementados |
| O0/O1/O2 | `done` / `done` / `done` (`0.5.0-dev`) | O1: SCCP, BCE, DCE, SimplifyCFG; O2 inclui `OPT.1–7` (`AnalysisManager`, `LoopForest`, `PlaceAliasAnalysis`/`MemoryEffects` com resumos `alias_metadata`, VRA, `inst_simplify` + DomTree GVN, `MemorySSA` + load forwarding/DSE escalar, LICM, PEA, self-TCO, tree-shaking e inliner calibrado) + `LoopVectorizePass` (`OPT.8`: loops contados elementwise `F32x4`/`I32x4`/`F64x2`/`I64x2`, redução `I32x4`, `IndexAccess`/`Len` e guarda livre de overflow) + `SlpVectorizePass` (`F32x4`/`I32x4`/`F64x2`/`I64x2`, stores contíguos `in_bounds`, reduções `I32x4` e árvores de registradores); diagnósticos `V001..V008` (RFC 0044) e `V006` em `contract_purity` catalogados; promoção a `gold` publicado aguarda `S0 / Gate` e runners multiplataforma |
| Memória: F2, G2, BC.1a, BV.1–3, AUD.0–5 | `done` nos recortes publicados | borrows, contratos de retorno, carriers/views, drops de strings e fallback GenRef; não equivale a provar todos os retornos/agregados/FFI |
| GenRef R0 | `Frozen-R0` | host/thread-confined, contratos e medição preservados; concorrência de handles/FFI/persistência não entram implicitamente |
| A4 / layout | `done` no recorte | LayoutEngine por alvo, classificação ABI e nichos admitidos; `@Repr("C")` tem política própria, raw ptr/GenRef não recebem nicho por suposição; SOO/tagging/reordenação universais não são garantias |
| CATCH / UNSAFE / ASYNC | `done` no recorte | catch e blocos unsafe já baixam para AMIR; async/await usa corrotina e limites A3/SL_R, ao contrário de lambdas ainda rejeitadas |
| A2 / A3 | `partial` / `done` no recorte | flags/anotações e observação de efeitos existem, capabilities/inferência completa têm contrato próprio; modelo async do compilador não equivale a runtime multiplataforma completo |
| Projeto/pacotes, T2/T3, visibilidade | `gold` no escopo publicado | `arandu.toml`, lockfile, dependências fixadas por digest/commit, new/init/tree/audit/vendor/verify/update, módulos e visibilidade; registry/build scripts/mixed targets não são garantias atuais |
| SYN.4.1/.2, SYN.5, TYP.4 | `done` no recorte | patterns qualificados/compostos, membros contextuais e const generics de `StaticMatrix`; formas mais amplas precisam de contrato próprio |
| DX / L0–L3 / IDE | `done` com evidência publicada | diagnósticos estruturados, UTF-16, cancelamento, apresentação compartilhada e VSIX instalado; budgets/endurance permanecem verificações recorrentes |
| PERF | `done` no recorte dev/debug | timers, tracing/self-profile e explain-rebuild; não prova automaticamente RSS, perf counters nem latência do produto |
| SL_T | `done` | harness e matriz nativa existentes; promoção `gold` exige o soak documentado, sem inferi-lo de uma execução verde |
| SL_P | `done` no recorte | worker pool bounded, redução e `AccumulatorInit` não-Copy; benchmark versionado existe; promoção depende de evidência específica de plataforma e transporte/drop |
| SL_R | `partial` | executor cooperativo, wakers, timers e reactor Linux epoll/io_uring; slots i64, hosts C e registro de sockets Win/macOS têm limites explícitos |
| SL_S-Core / SL_S-Host | `partial` | core, alloc, I/O em memória, FS por caminhos e processos; allocator/OOM/drop, targets freestanding e capabilities não estão integralmente fechados |
| CTFE CT.0–5 | `partial` na RFC ampla | núcleo público integrado; VM/superfície admitidas `done`; ver matriz específica abaixo |
| DIST.1/.2/.4 | `done`, publicados na 0.1.10 | empacotador TAR/ZIP, assets/checksums e CLI archive validate nativos; DIST.3 ainda parcial |
| E2 / ciclo de pacotes E4 | `done` no recorte | `arandu doc` HTML/JSON/Markdown e comandos de projeto/dependências; não há promessa de `arandu pkg`/registry |
| RFC 0022 / RFC 0027 / RFC 0025 | `done` nos recortes (`0.4.0-dev`–`0.5.0-dev`) | AranduSmith e matriz diferencial; `--size`/`-Oz`, alcance e `RuntimeRequirements` unificado nos 4 backends (C, LLVM, Cranelift e Wasm), gate `--freestanding` (RFC 0017) nos 4 backends, `ar_task_arena_fast_state` com `memory(inaccessiblemem: read)` na presença de corrotinas (RFC 0008 × RFC 0043), query Salsa `instance_opt_summary` hash-estável (`FuncMemoryAttrs` + `RuntimeRequirements`) e `collect_program_opt_summaries` semeando `alias_metadata`, certificados `BoundsProofCertificate` (`CompilerArtifactKind::Proof`) + `JobKey::Verification` no LSP, `TestResult` hermético no `ARANCAS` + `--no-cache`, daemon quente para `arandu run`, `arandu semver-check` v1 (superfície pública + `@Effects`), fatos de fluxo/guarda e intervalos `ValueRangeInfo` em `T102` (RFC 0036 × `OPT.4`), drenagem de imports residuais da fachada `arandu_semantics::` e reconciliação dos relatórios `docs/releases/0.4.*.md`; RFC 0025 (`-Zremarks=opt|missed|analysis|all|json`, `arandu opt-test`, `OptFuzz` metamórfico com redutor) implementado |

### Releases e campanhas encerradas

| Marco | Evidência e limite |
| --- | --- |
| S0–S3, decomposição, PascalCase, minimal/project lifecycle | decisões integradas; contratos técnicos preservam escopo, evidência histórica e resíduos; não são campanhas a reabrir integralmente |
| 0.1.7 / 0.1.8 | releases anteriores registradas no Git e em [releases/](releases/); não transferir prova de uma versão para outra |
| 0.1.9 | CTFE e redução de código integrados; distribuição Windows reprovada com LNK1181; tag imutável, [relatório](releases/0.1.9.md) preservado |
| 0.1.10 | publicada em 2026-10-15, commit `7df12f7a36ed872ea6c04287cb4e536525bc5291`; [Release 38779239029](https://github.com/arandu-lang/arandu/actions/runs/38779239029) verde, SDK/VSIX e archives públicos testados em Linux x86-64, Windows x86-64 e macOS ARM64; [relatório](releases/0.1.10.md) |

O smoke instalado da 0.1.10 inclui CTFE: check/run/build, execução nativa,
reutilização incremental e limite de fuel. Isso fecha essa prova específica;
não promove toda a RFC 0013, O2, async ou paralelismo a suporte irrestrito.
Falhas locais posteriores devem ser diagnosticadas sem apagar a evidência da
release. A auditoria local de 2026-10-15 observou variabilidade do gate LSP
`stdio_cold_initialize_p95_stays_within_budget`: 368/360 ms em falhas e 2,86 ms
em repetição aprovada; não há causa isolada nem gate global verde nessa rodada.

### Alterações locais e evidência de validação

A base publicada acima continua sendo a 0.1.10. Em 2026-10-16, o worktree
contém alterações ainda não publicadas para métodos inerentes de primitivos,
resolução de módulos implícitos, completion e stdlib. Presença de código/testes
não comprova integração ou suporte publicado. A auditoria documental preserva
essas alterações e não as classifica como entregues na 0.1.10.

A sequência obrigatória e os checks extras da consolidação documental anterior
passaram, incluindo `cargo test --workspace --locked` com quatro threads de
teste. Esses resultados pertencem àquela execução; alterações posteriores no
código exigem uma nova validação. A tentativa seguinte de 2026-10-16 aprovou
check/rustdoc/diag-docs, mas encontrou falhas de formatação/Clippy nas alterações
Rust e teve `cargo test` encerrado por SIGKILL durante compilação. O código
mudou durante essa tentativa, portanto ela não valida um snapshot estável.
A variabilidade histórica de initialize continua registrada para investigação,
mesmo após uma rodada completa verde anterior.

## Fila de execução

Ordem imediata para a próxima campanha, mantendo correções independentes na
0.1.x quando necessário. DIST.3, GATE.LSP, NUM.C, WASM.CFG e os métodos de
primitivos saíram na v0.1.11 (2026-10-26) e deixaram a fila; HOT.2–6 e
WASM.FLOAT saíram na v0.2.0 (2026-11-06).

| Prioridade / ID | Trabalho aberto | Dono e prova de saída |
| --- | --- | --- |
| P0 / AUD.ELF | auditar o patch ELF da 0.2.0: `.eh_frame`/CFI de uma função cujo prólogo muda e relocação `Absolute64` aplicada num executável PIE | concluído na `0.3.0-dev`: nenhum defeito alcançável (o Cranelift AOT não emite unwind e, com `is_pic`, não gera `Absolute64`); o patch passa a recusar CGU com `.eh_frame` mudado (layout schema 4), relocação absoluta em PIE e relocação fora de alcance, caindo no link completo; regressão em `cli_elf_in_place_linker.rs` |
| P1 / BENCH.2 | corpus representativo e contadores determinísticos de trabalho para os gates da 0.3.0 | concluído na `0.3.0`: corpus `representative` (diamante, structs com destrutor em `Vec`, genérico e instâncias, chamador único), classes `generic-body`, `new-instance` e `direct-call-signature`, schema 4 com units reexecutadas, memos verificados e arquivos recompostos; resultados em [benchmarks](benchmarks/README.md) |
| P1 / AGG.1 | reproduzir e classificar gaps de lifetime/cleanup dos fallbacks admitidos; correção local de GenArena.get com Copy e novo getRef para impedir duplicação de owners. Corrigido na v0.2.0: o vazamento do Cranelift em agregados com view (`Option<ref T>`; ~225 B por `GenArena.getRef`), por admissão de carriers no scratch da invocação, retornos `ref` com resumo provado e handle por escalares no `GenArena` | MIR/backends; resultados corretos, alloc/free e RSS limitado: `cli_agg_endurance` em C (ASan/LSan e RSS) e na JIT (RSS) passa; resultados `ptr`/`ref` promovidos pela análise de escape de endereço no AMIR (`agg1_pointer_results.aru`); residual documentado em ABI/layout (funções que tomam o endereço do próprio armazenamento, carriers no Wasm), destino dual-locus (RFC 0043) |
| P2 / CT.4–5 e IDE | campanha de editor/playground e ampliação do corpus real | query/IDE/web/extensão; prova correspondente, sem equiparar smoke instalado ao universo de alvos |
| P2 / SL_T, SL_P | fechar soak e evidência nativa específica antes de promover `gold` | harness/runtime; artefatos versionados por campanha e matriz descrita nos contratos |

## Campanha autorizada 0.1.11 — fechamento da stdlib

Em 16/10/2026 o escopo foi ampliado explicitamente pelo mantenedor: fechar
as alterações locais e os bloqueadores, e implementar a fundação abaixo antes
da 0.2.0. A tabela registra entregas autorizadas, não funcionalidades publicadas.
A campanha fechou com a v0.1.11 (2026-10-26). ST.2d (ARM) e ST.12b
(macOS/BSD) seguem parciais: o que falta é execução nativa, que a matriz do
workflow de release da 0.2.0 cobre; a extensão do escopo não reduz as provas
nem promove suporte por inferência.
Como evidência histórica, o snapshot de 17/10 passou nos gates ordenados, em 3.184 testes nextest
(sete ignorados), doctests, determinismo e checks documentais/arquiteturais.
O C SIMD passou também em ASan/UBSan; os checks Rust de Windows/macOS usaram
`blake3/pure`. Instalador e Extension Host mantêm a evidência histórica de 16/10. A [arquitetura da stdlib](arandu-stdlib-architecture-v0.1.md#evidência-local-desta-revisão)
registra o alcance dessa prova. A revisão de 18/10 usa validação direcionada por
camada, conforme AGENTS.md; a prova global anterior não certifica automaticamente
as mudanças posteriores. A matriz instalada da candidata ainda é pendente.

A campanha também absorveu a rodada de ergonomia da linguagem que estava sem
documentação e sem cobertura: byte literals (`b'A'` e `b"..."` com payload cru,
inclusive não-UTF-8), pipe `|>`, argumentos rotulados/shorthand, default de
campo, `.len`, `.Variant`, `let … else`/`guard … else`, iteradores de
`core.iter`, parsing de inteiro, métodos de slice e escrita em `std.fs`. O
relatório de [0.1.11](releases/0.1.11.md) lista a superfície e as regressões; as
fontes de verdade de sintaxe são `arandu-lexer-v0.1.md`, `arandu-parser-v0.1.md`
e `arandu-ast-v0.1.md`.

| ID | Entrega | Estado / critério de saída |
| --- | --- | --- |
| ST.0 | consolidar primitivos, Decimal e alterações locais | `done` (v0.1.11, SDK instalado testado pelo workflow de release); Decimal com overflow checado, comparação exata, HalfEven e conversões validadas no corpus contratual e no oráculo inteiro independente executados nos três backends (C/Cranelift/Wasm); gates locais passaram; manter as provas de métodos/imports/completion e cutoff no SDK instalado |
| ST.1 | `core.math`: sqrt, sin/cos/tan, pow, log/exp e PI/TAU/E | implementação escalar local; corrigidos trunc acima de 32 bits, round, escala extrema de exp, potências subnormais e overflow intermediário de cbrt; regressões independentes IEEE/f64 nos três backends; oráculos trigonométricos (sin, cos, tan) e logarítmicos (ln) com tolerâncias ULP e bordas fechados e validados em JIT, C (Clang -O0/-O2 UBSan) e Wasm; perfis float32 e matriz instalada pendentes |
| ST.2 | `core.simd`: seis vetores de 128 bits | implementação local de tipos canônicos, métodos/intrínsecos tipados, layout 16/16, AMIR e Cranelift/C/Wasm; máscaras/comparações/select, wrapping e slices com bounds; escrita segura usa `mut []T` afim (`MutableSlice` aposentado na `0.3.1`), construtores brutos exigem `unsafe`; backing heap do compilador alinhado a 16; CTFE concluído e verificado na VM com suporte a 128-bit hardware vectors, splat, extract/insert, ops, select, shuffle e intrínseco abort; faltam provas do SDK instalado na matriz nativa por alvo (RFC 0038) |
| ST.3 | Q8.8/Q32.32 e correção de Q16.16 | implementação local; oráculo i128, JIT/C com UBSan/Wasm; 384 pares inteiros e gates locais passaram; conversões float validadas com clamping e oráculo diferencial nos três backends; matriz instalada pendente |
| ST.4 | contagem/reversão de bits em `core.num` | implementação local u32/u64 nos três backends e avaliação puramente escalar no CTFE (popcnt, clz, ctz, bitrev); zero definido; identidade ABI explícita e validação de assinatura antes do codegen; integração local e testes de CTFE validados; matriz instalada pendente |
| ST.5 | atomics reais como pré-requisito de compartilhamento | implementação local SeqCst em C/Cranelift/Wasm com assinaturas e armazenamento validados; primitivas de sincronização e Arc têm bounds canônicos específicos, sem liberar ponteiros arbitrários; wrappers atômicos comuns ainda exigem mut ref para escrita; fechar matriz instalada |
| ST.6 | `alloc.boxed.Box<T>` | implementação local nativa e Wasm; Cranelift/JIT, C O0/O2 UBSan e Wasmtime executam drops aninhados/ZST, movimento e mutação com a mesma transcrição; rejeição de escapes/aliases/forja passou; falha de alocação injetada em C (`--wrap=malloc`): `tryNew` retorna `Err` e destrói o payload uma vez, `new` aborta; JIT/Wasm sem ponto de injeção; falta prova específica pelo SDK instalado |
| ST.7 | `alloc.rc`/`alloc.arc` | implementações locais; Rc.tryUnwrap impede ressurreição por Weak; Rc e Arc abortam antes de overflow (sem wrap nem saturação, como Rust/Swift), com regressões white-box de strong/weak clone/downgrade/upgrade no limite e controle em limite−1 em JIT/C O0/O2/Wasm; Arc usa CAS e trava da contagem fraca; Arc/ArcWeak exigem T:Send+Sync; falha de alocação injetada em C para Rc/Arc (`tryNew` Err com drop único, `new` aborta); contratos Rc/Arc executados em Wasmtime; JIT/Wasm sem injeção de OOM; falta prova específica pelo SDK instalado |
| ST.8 | `alloc.slab` e deque circular | Slab/deque executados no contrato CLI em JIT, C O0/O2 UBSan e Wasmtime; reuso de slot, crescimento/wrapping e elementos String; transcrição de drops não-Copy do deque (pop, crescimento por movimento, backMut, clear, drop final) idêntica nos três backends; corrigidos overflow de capacidade (aborta antes do limite, regressão `usize::MAX`) e os acessores get/getMut/front/back do deque e `Vec.getMut`, rejeitados por O010 em toda instanciação |
| ST.9 | `std.random` | correções locais: fórmula xoshiro256++/seed zero, faixa int completa, entropia sem fallback fraco e tryFromEntropy falível; 136 vetores determinísticos em JIT/C/Wasm e injeção de falha C passaram; PRNG determinístico Wasm executa sem imports de host (poda aplicada também ao perfil padrão); entropia continua efeito de host; faixas float (`genRangeFloat` e `nextFloat`) validadas em JIT/C/Wasm; fechar execução por alvo; PRNG não é CSPRNG |
| ST.10 | `sync.mutex`/`sync.rwlock`/`sync.condvar` nativos | implementação local com mutabilidade interior canônica, guardas afins ligadas ao proprietário, leitores compartilhados e escritores FIFO por fases; Condvar libera/reobtém MutexGuard, timeout monotônico e notify sem wrap da sequência; sem polling; cancelamento POSIX diferido no mirror C; integração cooperativa do executor e matriz nativa instalada continuam distintas (RFC 0039) |
| ST.11 | `std.thread` e JoinHandle/parking | implementação local de IDs/park/unpark e spawn<A,R,J> por ThreadJob tipado; `move || ...` sem parâmetros e com capturas próprias Send baixa para struct de captura e `run()` (promovido na 0.1.11; capturas pelo resolver, desestruturação única de `self`, `return` local à closure); closures sem move ou com parâmetros continuam U001; referências continuam T025; argumentos/jobs/resultados Send, buffers alinhados, join e drop que aguardam/limpam exatamente uma vez; retenção JIT inclui descendentes e join/drop concorrentes; parkTimeout interrompido por unpark com prazos monotônicos, tokens coalescentes e saturação de limites em C/Rust; rejeição em tempo de compilação em wasm32 (U001) e, em alvo bare-metal, T099 para `std.thread`/`std.fs`; closures gerais da RFC 0032 e unwind recuperável permanecem fora do contrato; fechar matriz nativa instalada |
| ST.12 | filesystem por capacidades `Dir` (RFC 0016) | implementação Linux local com openat2 BENEATH/NO_SYMLINKS/NO_MAGICLINKS e pais pinados em mkdir/unlink; regressões JIT/C com UBSan e runtime passaram para caminhos absolutos, traversal, symlinks e rename da raiz; sem fallback inseguro; macOS/BSD têm recorte de um componente com O_NOFOLLOW/O_DIRECTORY/fstat em Rust/C; flags create/truncate sem write rejeitadas; Windows confina por `NtCreateFile` relativo (ver ST.12b); `File.fd` é privado, `close` invalida e o destructor evita double close. Permanecem sem prova de pacote instalado os contratos específicos de filesystem por alvo. |
| ST.13 | DNS/UDP e reactor multiplataforma | Reactor registra sockets TCP em Linux (epoll/io_uring), macOS/FreeBSD/OpenBSD/NetBSD/DragonFly (kqueue) e Windows (WSAPoll), com contrato único: one-shot por registro, readiness independente de timer, ids de reactor com geração e close com registro ativo seguro; outros hosts falham fechado com `REGISTER_UNSUPPORTED` (-2). Compilado para macOS e Windows; promoção exige os testes `reactor_runtime::tests::readiness` verdes em runners nativos macOS e Windows; as BSDs seguem só com gate por `cfg`, sem CI. DNS/UDP inalterados; registro de UDP no reactor fica fora do escopo |
| ST.14 | `crypto.hash` SHA-256/BLAKE3 | implementação escalar local; vetores independentes de streaming/padding/chunks/árvore e snapshots passaram em C/Cranelift/Wasm; sem autenticação/keyed/XOF; matriz instalada e promoção pendentes |
| ST.15 | `math.big.BigInt`/`BigDecimal` (RFC 0037) | `done` localmente; camadas 1–3 ativas com adições de `divRem`, `div`, `rem`, `divAssign`, `remAssign`, `BigDecimal.mul`, operações de bit e representação de limbs; oráculo diferencial independente contra `num-bigint` (dev-dependency) com 59 casos curados cobrindo além de 128/256/512 bits executado e validado em JIT (Cranelift), C (Clang -O0 e -O2 com UBSan) e Wasmtime; a execução no Wasm revelou e corrigiu um double free do backend em locais agregados reatribuídos em loop (BigDecimal.add travava). |
| ST.16 | promoção da candidata | `done`: v0.1.11 publicada em 2026-10-26 (PR #35 com `S0 / Gate` verde, tag `v0.1.11`, release com archives instalados e testados em Linux x86-64, macOS ARM64 e Windows x86-64). |

A ordem de execução é: bloqueadores e ST.0 → aritmética/ST.3/ST.4 →
fundação de memória e atomics → coleções/precisão arbitrária → serviços e
concorrência → SIMD/math e integração final conforme dependências. Frentes
independentes podem avançar em paralelo. ST.11 inclui fixar e implementar o
entrypoint de thread e o transporte possuído de capturas/retornos. Qualquer
recorte de chamadas/capturas necessário à API autorizada deve ser antecipado
para essa campanha; LAMBDA na 0.3.x descreve a expansão geral posterior, sem
adiar um pré-requisito da mesma API de threads. Os contratos técnicos mantêm
design e limitações; esta é a única fila permanente.

### Etapas de fechamento das RFCs 0014, 0016, 0038 e 0039

As etapas abaixo detalham ST.2/ST.10–12; continuam pertencendo à campanha
0.1.11 e não são transferidas automaticamente para 0.2.x por estarem abertas.

| Etapa | Estado | Próxima entrega verificável / proprietário |
| --- | --- | --- |
| ST.2a — representação e execução interna | implementada localmente | seis formas, layout e AMIR; JIT/C/Wasm, wrapping, memória, shuffle, ABI interna e hashes; middle/MIR/backends |
| ST.2b — identidade e frontend | implementada localmente | autoridade stdlib explícita por arquivo, aliases/reexports por SymbolId, assinaturas exatas e métodos genéricos sem reconhecimento por nome solto; preservar cutoff e validar drivers/SDK |
| ST.2c — API fonte e memória | implementada localmente | API nativa, índices checados, backing 16-aligned, loads escalares e stores com `mut []T` exclusiva; garantir a mesma prova nos artefatos instalados e alvos de 32 bits |
| ST.2d — máscaras e portabilidade | parcial | comparações/select/reduções e contrato NaN/zero implementados; executar matriz instalada/ARM e medir workloads antes de anunciar desempenho |
| ST.10a — evento de sequência | implementada localmente | filas por endereço, validação/timeout/notify e isolamento de tokens; runtime Rust/C, JIT e host Wasm explícito |
| ST.10b — locks compartilhados seguros | implementada localmente | UnsafeCell não-Copy/não-Sync, Mutex/RwLock com bounds distintos e guardas que conservam empréstimos até dentro do mesmo bloco; validar SDK instalado |
| ST.10c — Condvar com guarda e PFLock | implementada localmente | release/sequence-wait/reacquire, fases por filas reais e contadores checados, cancelamento POSIX diferido; sem garantia de quatro bytes ou prazo de parede; promover somente após matriz nativa |
| ST.11a — identidade e estacionamento | implementada localmente | IDs sem reuso, park/unpark e aposentadoria TLS/FLS; parkTimeout com prazo monotônico e interrupção por unpark validado em C/Rust; wasm32 rejeita primitivas de threads com U001; validar matriz nativa instalada |
| ST.11b — spawn e JoinHandle | implementada localmente; promoção pendente | ThreadJob tipado e possuído transporta argumentos/capturas e resultados Send; a branch atual baixa o recorte `move || ...` (zero parâmetros, capturas próprias Send) para struct de captura e `run()`; validar cleanup/drop, retenção JIT e packages nativos; closures gerais/unwind continuam fora do contrato |
| ST.12a — confinamento Linux | implementada localmente | openat2 e pais pinados, flags destrutivas rejeitadas e provas de symlink/traversal/rename |
| ST.12b — macOS/BSD e Windows | parcial | Windows implementado localmente: token = descritor CRT (`_open_osfhandle`) que possui o HANDLE sem truncamento, `_close` único; `NtCreateFile` relativo a `RootDirectory` com `OBJ_DONT_REPARSE`/`FILE_OPEN_REPARSE_POINT` e checagem de atributos; rejeição de ADS, dispositivos, separadores, `..`, absolutos/UNC e ponto/espaço finais; deleção POSIX com fallback; Rust/JIT e C alinhados, cross-check/clippy verificados em Linux. Pendente: execução nativa em runner Windows e macOS/BSD |
| ST.12c — adoção de capacidades | implementada localmente | privacidade/lifecycle integral de File (`File.fd` é `private` com construtor interno `File.fromRaw`), migração das aberturas legadas e regressões de capacidade com drop seguro; garantir testes na matriz instalada |
| RFC 0014 — poda de imports | implementada localmente | mesma closure nos perfis padrão/size/component, incluindo WIT; efeitos vivos exigem host, indiretas gerais continuam fora do lowering atual |

## Plano de longo prazo por série

As séries organizam o trabalho; não são promessa de entrega de toda RFC
associada. Cada candidata declara seu recorte e limitações antes da promoção.

| Série | Resultado principal | Dependências / gate | Estado |
| --- | --- | --- | --- |
| 0.1.x / 0.1.11 | fundação publicada e fechamento autorizado da stdlib | bloqueadores, ST.0–16, regressões e distribuição do pacote exato | 0.1.11 publicada (2026-10-26) |
| 0.2.x | motor quente e imagem dev recuperável | sessão Salsa viva, protocolo/fallback, equivalência clean e p95 ≤100 ms em edição de corpo no host/corpus de referência | 0.2.0 publicada (2026-11-06); p95 registrado, não imposto |
| 0.3.x | granularidade por instância, closures, reflexão, holes e caminho quente nas três plataformas | gates de trabalho determinísticos (corte por símbolo, composição incremental, memos), patch/daemon em ELF, Mach-O e PE, LAMBDA L1–L3, `types.info<T>()` e holes `todo`; p95 registrado, não imposto | 0.3.0 publicada (2026-11-27, [relatório](releases/0.3.0.md)); 0.3.1 fecha `INC.3d/3e` e `PLAT.2–3` (validação nativa de `PLAT.2–3` em CI pendente) |
| 0.4.x | qualidade de código de release mensurada (`0.4.0-dev`) | `OPT.1–7`, remarks/oráculo (RFC 0025), backend LLVM textual opt-in com metadados `noalias`/`memory` (RFC 0031) e `--c-style=pretty` (RFC 0018) implementados e verificados localmente no Linux; aguarda `S0 / Gate` e runners multiplataforma para publicação | O2 `done` (`0.4.0-dev`); LLVM opt-in `done` (`0.4.0-dev`); distribuição multiplataforma LLVM `planned` |
| 0.5.x | contratos portáveis de ABI, recursos, convergência entre fases e interoperabilidade | Blocos A/B/C implementados localmente: `MemoryPolicyConfig` (input Salsa), `TaskArena` disjunto no Wasm + guarda `Suspend`+`TaskArena` no inliner, `EffectFlags::{TASK_ARENA, MUTATES_ARG}`, `RuntimeRequirements` unificado em `arandu_middle`, `alias_metadata` no AMIR `O2` e backend C (`AR_RESTRICT`/`AR_PURE`/`AR_CONST`), `ParkingLot` unificado (`waker_runtime`/`native_thread`), daemon de teste portável (Unix+Windows), `SlpVectorizePass` + `OptFuzzPolicy::SlpPolicy`, otimização AMIR paralela determinística, modo `--machine` (`arandu.machine.v1`) e contexto `@Effects(...)` em holes `T102`; próxima fila de throughput: Loop Vectorizer no `arandu_mir`, emissão direta Zero-Linker (ELF/Mach-O/PE), locais relativos ao item (RFC 0042 §8.13) e cache Salsa/CAS único (`CACHE.1–4`) | base `partial`; expansões `planned` |
| 0.6.x | ferramentas e armazenamento sustentáveis | CAS/GC/formatos compatíveis quando justificados; documentação/pacotes existentes evoluem, REPL/bindgen/linter por contrato | base `partial`; expansões `planned` |
| 0.7.x | convergência dos contratos candidatos à estabilidade | fechar inventário público, deprecações, ambiguidades de linguagem e incompatibilidades entre alvos suportados; com a linguagem estável, locais relativos ao item (RFC 0042 §8.13, custo do `let` novo dentro do arquivo) | `planned` |
| 0.8.x | endurance e distribuição de candidata a 1.0 | soak, fuzz/sanitizers, consumo prolongado, upgrades e recuperação com SDK público | `planned` |
| 0.9.x | congelamento de contrato e RCs de 1.0 | migração publicada, corpus de consumidores, nenhuma falha bloqueante nos gates definidos | `planned` |
| 1.0 | linguagem/stdlib/CLI e matriz de suporte explicitamente estáveis | política de compatibilidade, documentação, diagnóstico e distribuição consistentes; zero bloqueadores conhecidos no escopo | `planned` |
| 1.x | manutenção e evolução compatível do contrato estável | correções e adições preservam compatibilidade documentada, migração/avisos para deprecações e gates de consumidores; novos backends não ampliam suporte por inferência | direção de governança, sem calendário |
| 2.0 ou novo contrato incompatível | mudanças incompatíveis somente quando justificadas | RFC aceita, alternativa/migração explícita, coexistência quando necessária e evidência de consumidores; não é destino automático de uma proposta atual | sem escopo de funcionalidades definido |
| pós-1.0 / trilhas independentes | auto-hospedagem e extensões de domínio | projeto, mantenedores, contratos e provas próprios; não bloqueiam 1.0 por existir uma RFC | pesquisa/proposta |

```mermaid
flowchart LR
    V01["0.1.x • fundação publicada"] --> V02["0.2.x • motor quente publicado"]
    V02 --> V03["0.3.x • instâncias"]
    V03 --> V04["0.4.x • otimização medida"]
    V04 --> V05["0.5.x • ABI e recursos"]
    V05 --> V06["0.6.x • ferramentas e cache"]
    V06 --> RC["0.7–0.9 • convergência e RCs"]
    RC --> V1["1.0 • contrato estável"]
```

A sequência representa gates principais; correções e trilhas independentes
podem avançar em paralelo sem promover propostas automaticamente.

### 0.2.x — Motor quente e imagem dev

A 0.2.0 exige HOT.1–6 e o fechamento da campanha de stdlib ST.0–16
autorizada acima. Patches seguintes ampliam o corpus e cobertura e
corrigem problemas mantendo o contrato. O `p95` é ponta a ponta até o artefato
publicado; amostras, aquecimento, perfil e exclusões precisam ser explícitos.
Na 0.2.0 o p95 é registrado, não imposto: o host de referência não foi
certificado e, por decisão do mantenedor (2026-11-06), o limite passa a gate
quando houver um host de referência declarado.

| Etapa | Entrega | Aceitação |
| --- | --- | --- |
| HOT.1 — medir antes | expandir `xtask bench-incremental`; corpus pequeno/médio/representativo, edições repetidas e descrição de host/filesystem/toolchain | p50/p95, CPU/RSS, queries, CGUs e fases; o harness mínimo atual prova determinismo, não o gate de latência |
| HOT.2 — sessão | extrair configuração/inputs/análise/codegen/publicação da execução batch e preservar DB entre builds | corpo privado não invalida exports/CGUs irmãs sem necessidade; trocar target/opções/stdlib/toolchain invalida o estado correto |
| HOT.3 — serviço local | protocolo versionado, endpoint com ownership local, supervisor, isolamento por workspace/configuração, fila limitada/coalescida, prioridade e cancelamento | clientes concorrentes e falhas não causam deadlock, starvation nem resultado stale; nenhuma serialização da DB Salsa |
| HOT.4 — publicação | imagem dev recuperável com ranges/páginas ou CoW quando disponível; artefato publicado/CAS imutável | staging e publicação atômicos; ausência de suporte usa fallback; hardlink não autoriza mutação de objeto compartilhado |
| HOT.5 — recuperação | kill durante análise/codegen/publicação, cache corrompido/incompatível e reinício | fallback transparente ao CLI batch e equivalência byte a byte com clean; não aceitar estado não verificado |
| HOT.6 — promoção | workloads prolongados, repetição de edições e matriz nativa instalada | RSS/filas limitados e p95 ≤100 ms para corpo no host de referência; CI compartilhada registra tempos sem impor esse limite |

Não são gates automáticos da 0.2: todo CAS global, hidratação binária da IR,
LLVM como backend promovido, metaprogramação ampla, todas as otimizações de LUT,
ABI pública geral ou self-hosting. Bugs de correção e falhas de integridade
continuam bloqueantes.

O código de interoperabilidade freestanding foi iniciado nesta branch com o
backend LLVM, sem substituir HOT.1–6 nem promover suporte público. As triples
canônicas são
`thumbv6m-none-eabi`, `thumbv7em-none-eabihf` e
`riscv32imc-unknown-none-elf`. O produto padrão é
objeto, IR (`--emit=llvm-ir`) ou `--crate-type=staticlib`. Um ELF final existe
somente quando o usuário passa `--linker-script`. O compilador não adivinha
mapas de memória do chip. `core` permanece freestanding; `std.thread` e
`std.fs` em alvo bare-metal produzem T099. O recorte `move ||` sem parâmetros
e com capturas próprias Send baixa para uma struct de captura e `run()`;
closures gerais continuam U001.

Esses produtos e o `@Export` correspondente foram promovidos para o contrato
0.1.11, com prova local de compilação/link (`clang -Werror` do cabeçalho por
alvo, `ld.lld`, símbolos do staticlib) e sem execução em hardware; RISC-V usa
`riscv32-unknown-none-elf` + `-march=rv32imc -mabi=ilp32`. Callbacks seguem o
caminho em etapas da RFC 0030 §3.2.2. A remoção de
aliases legados de anotações só pode entrar na fronteira 0.2.0 com decisão
explícita, release notes e regressões de migração; não é requisito para
promover o serviço quente.

### 0.3.x — Instâncias, closures e staging delimitado

Por decisão revisada do mantenedor (2026-11-24), a 0.3.0 priorizou o fechamento
da campanha de solidez e polimento da linguagem (Ondas 1–7 e A–D), juntamente
com `LAMBDA`, `CT.NEXT`, `TYP.NEXT`, `D0`, `HW.1–9`, `INC.3a–c` e `PLAT.1`.
A 0.3.1 conclui `INC.3d/3e` e `PLAT.2–3`, encerrando a série 0.3.x.

| ID | Base atual | Trabalho / gate |
| --- | --- | --- |
| Solidez da Linguagem (Ondas 1–7) | publicada na `0.3.0` (2026-11-27) | fronteira `@Unsafe` para `ptr[T]`, `T?` como açúcar de `Option<T>`, `str` vs `String`, `Send`/`Sync` estrutural com destrutores, drop flags reais + retirada de `O007` + loop reverso de array, `ref`/`mut ref` canônico, `Clone`/`Eq`/`Display`, Maranget exhaustiveness + `or`-patterns aninhados com guarda, `Option.asMut`/`Result.asRef`/`asMut`/`HashMap.getMut`/`GenArena.tryGet*`, `Range` variável em indexação/for, tipo `!`, thunks `@Export`, diagnósticos sem jargão e `pin_free` com campos |
| Polimento da Linguagem (Ondas A–D) | publicada na `0.3.0` (2026-11-27) | Onda A: thunks C-ABI em `@Export`, ABI `extern "arandu-intrinsic"` com autoridade `trusted_stdlib`, `dual_locus` multi-bloco com rewind/alloc e rejeição `wasm32` (`T099`); Onda B: `NonNull<T>` / `mem.forget` / niche de `Option<Box<T>>`, distinção `func(A) -> R` vs `(A) -> R` vs `own () -> R + Bounds`, atributos `@NoSend`/`@NoSync`/`@UnsafeSend`/`@UnsafeSync` e precedência de `?` (`[]int?` ≡ `[](int?)`); Onda C: `Index<Idx, Out>` / `IndexMut<Idx, Out>` em `std.core.ops`, lowering em `lower_hir`, preservação de `O015MoveOutOfIndex` e fast paths nativos; Onda D: `String.asStr(): str` com `may_borrow_paths`, interpolação via `fmt.Display`, ordenação `<`/`<=`/`>`/`>=` de `str`, métodos em `mut []T` + retirada de `MutableSlice`, intrínseco `abortWithMessage` em `Option`/`Result.expectOrAbort`, `Option.take`/`replace` e limites `mem.maxAllocBytes`/`mem.maxAllocElements` em `std.alloc` |
| INC.3a–e | `INC.3a–c` publicados na `0.3.0`; `INC.3d/3e` implementados na `0.3.1-dev` (2026-12-01) | corte nos importadores diretos (`INC.3a`), `declaration_slice` por símbolo (`INC.3b`), composição incremental por arquivo (`INC.3c`, 9→1 arquivos recompostos), regressão de teto de memos + endurance 1000 edições (`INC.3d`) e entrega não agregada indexada às CGUs com `CguProgramIndex` e `CRANELIFT_IDENTITY` 0.138.0 (`INC.3e`); resultados em [benchmarks](benchmarks/README.md) |
| PLAT.1–3 | `PLAT.1` publicado na `0.3.0`; `PLAT.2–3` implementados localmente na `0.3.1-dev` (2026-12-01) | daemon Windows (`PLAT.1`), patch in-place Mach-O arm64 com `brk #0` e recálculo in-process de `LC_CODE_SIGNATURE` ad-hoc (`PLAT.2`), e patch in-place PE x64 com `/OPT:NOREF,NOICF`, `/MAP` (`link.exe`/`lld-link`) e recusa de `ADDR64` (`PLAT.3`); testes unitários cross-platform verdes no Linux, promoção aguarda runners nativos macOS arm64 e Windows x64 no CI |
| LAMBDA / [RFC 0032](rfcs/0032-closures-ossa-capture-modes-and-first-class-functions.md) | concluído na `0.3.0-dev`: L1–L3, `own once`, temporários e `extern "C"` validado | L1 callbacks não escapantes por desfuncionalização; L2 valor função `{code, env}` e chamada indireta nos quatro backends; L3 closures escapantes e com dono; capturas verificadas pelo OSSA e paridade C/Cranelift/Wasm |
| CT.NEXT / [RFC 0013](rfcs/0013-deterministic-ctfe-and-comptime-metaprogramming.md) §10.1 | C2 implementado na `0.3.0-dev` (2026-11-19): `types.info<T>()` em `std.core.types` devolve `TypeInfo` com caminho canônico do módulo declarante, `TypeKind`, layout do alvo, `[]FieldInfo`/`[]VariantInfo` e `isComplete` pela visibilidade da chamada; lowering após a monomorfização, igual no CTFE e em runtime; num `const` vive em armazenamento estático | API de reflexão (C3) e atributos executáveis ficam na 0.4+; padrões aceitam caminho de módulo (`types.TypeKind.Struct =>`) e `..` em struct; `let` ainda não desestrutura struct |
| D0 — dados estáticos com ponteiros | implementado na `0.3.0-dev` (2026-11-19) | imagem estática com objetos próprios e relocações nos 4 backends (Cranelift `write_data_addr`, LLVM `ptr`, Wasm endereço absoluto, C passo em `main`); `static mut` com `str`, `[]u8`, fatias e arrays de texto; `const` com fatia de elementos vive em armazenamento estático com origem `'static` no solver de empréstimos; CTFE avalia fatias e `ref` compartilhado (como `const fn` do Rust), `mut ref` segue fora (T044). Paridade JIT/`--opt`/C+ASan/Wasm/LLVM |
| WASM.PTRSTATIC — leitura de `ptr[u8]` em `static mut` | corrigido em `0.3.0-dev` (2026-11-27) | Wasm preserva `Ptr<T>` durante lowering de indexação e lê o endereço armazenado sem aplicar bounds check; `static_c_strings_agree_on_every_backend` executa o corpus no Wasmtime |
| HW.1–9 — instruções de hardware | implementado na `0.3.0-dev` (2026-11-18), sem prova em runner nativo | intrínsecos `*WithOverflow*`, `saturating*`, `bitRotate*`, `bitSwapBytes*`, `fma*`, `spinLoopHint`, `likely`/`unlikely`, atomics com ordem explícita; `AmirRvalue::Select` por if-conversion de diamante (braço `Nil` só para ponteiro); `@Cold`; métodos inerentes `checked*`/`saturating*` em `i32`/`i64`; `U8x16.highBitmask`, `loadUnaligned` e `Mask8x16.bitmask` sem laço por faixa; `HashMap` SwissTable com grupos de 16 bytes; `str.isAscii`/`eq`/`isValidUtf8` vetorizados. Paridade JIT/`--opt`/C/Wasm/LLVM e avaliação no CTFE. Gate: suítes por crate, fuzz `arandu_fuzz_support` e `cli_backend_parity` verdes |
| TYP.NEXT / [RFC 0036](rfcs/0036-typed-holes-and-integrated-semantic-tooling.md) | concluído na `0.3.0-dev`: variáveis de inferência no modelo do rustc (S1) e holes `todo` com T102 (H1) | S1 separação `constraint_gen`/solver com diagnósticos determinísticos; H1 holes `todo` com `DiagCode`, DTO no LSP e bloqueio de build/run/testes/CTFE; `dyn`/existenciais ([RFC 0034](rfcs/0034-adaptive-hybrid-polymorphism-and-witness-tables.md)) continuam propostas separadas |

A meta de instância não exige persistir Salsa. Formatos duráveis, se
necessários, serializam saídas canônicas versionadas fora do grafo, com
validação de compatibilidade e dependências explícitas.

### 0.4.x — Otimização e backend de release

Sequência executada na `0.4.0-dev`: provas de place/alias/efeitos → análises
reutilizáveis → passes cooperativos medidos → oráculo de codegen → promoção do
nível O2 e metadados LLVM. O1 permanece baseline seguro; promoção a `gold`
publicado depende de PR `S0 / Gate` e runners nativos Windows/macOS.

| IDs | Entrega | Estado e gate |
| --- | --- | --- |
| OPT.1–7 / [RFC 0033](rfcs/0033-amir-cooperative-optimization-place-provenance-and-memoryssa.md) | `AnalysisManager`, `LoopForest`, `PlaceAliasAnalysis`/`MemoryEffects`, dataflow/VRA, `inst_simplify` + GVN, `MemorySSA` + load forwarding/DSE escalar, LICM de memória/`GenGet`, PEA, self-TCO de agregados, tree-shaking e inliner O2 | `done` na `0.4.0-dev` (testes de crate, paridade O0/O1/O2, determinismo e guards de agregados); `S0 / Gate` pendente |
| AOT / RFC 0025 | `-Zremarks=opt\|missed\|analysis\|all\|json`, runner `arandu opt-test` (9 fixtures em `tests/opt`) e `OptFuzz` metamórfico com redutor | `done` na `0.4.0-dev` (`cli_opt_test` e `opt_fuzz` verdes no Linux) |
| LLVM / RFC 0031 | backend textual `.ll` opt-in, `noalias`/`nonnull`/`align`/`dereferenceable`/`memory(none\|read)`, `llvm.experimental.noalias.scope.decl`, `!alias.scope`/`!noalias` e `-Rpass=loop-vectorize`/`slp-vectorizer` | `done` no recorte opt-in na `0.4.0-dev` (`opt -passes='verify,default<O3>'` + `clang -O3` vs Cranelift); empacotamento/distribuição multiplataforma LLVM `planned` |
| GEN / REG / PGO ([RFC 0034](rfcs/0034-adaptive-hybrid-polymorphism-and-witness-tables.md)) | investigar monomorfização adaptativa e perfil guiado | `planned` / pesquisa; alocação física de registradores pertence ao backend; nenhum algoritmo ou zero-spill garantido pelo Arandu |
| C_PRETTY / RFC 0018 | CFG estruturado Beyond Relooper (`--c-style=flat\|pretty`), `while (1)`/`break`/`continue`/`switch`, nomes sem colisão | `done` na `0.4.0-dev` (`pretty_structurer_parity` + 137/137 `parity_tests` no Linux); legibilidade não equivale a certificação MISRA |

MLIR, Linalg/StableHLO e aceleradores não são requisito de um primeiro backend
LLVM. Metadados noalias dependem de prova de proveniência/alias e escopo de
validade; não marcar todas as operações de um bloco por existir um BorrowMut.

### 0.5.x — ABI, runtime e interoperabilidade

| IDs | Entrega planejada | Gate |
| --- | --- | --- |
| AGG.1–3 / ABI | lifetime dos fallbacks, retornos/views/agregados e calling conventions documentadas | phis em backedges, views cruzando branches, retorno Wasm, FFI e suspensão com ownership/drop; alloc/free/RSS e resultados nos três backends |
| ABI.COPY-RO | passagem indireta `readonly` sem cópia defensiva para parâmetros `Copy` grandes imutáveis em chamadas internas (não-`@Export`), complementando `ArgAbi::Indirect` e `LastUseMovePass` | prova de imutabilidade e ausência de aliasing com `mut ref` no AMIR, paridade entre Cranelift/C/Wasm/LLVM, preservação da ABI C em `@Export` e ganho medido em benchmarks representativos |
| UNION / ABI | consolidação de `union` / `@Union` (campos `Copy` sobrepostos em offset 0, leitura em `unsafe`) para FFI C e representações compactas/VM (`partial`: palavra-chave suave `union`, `@Union`, layout, leitura `unsafe` com `O012`, CTFE e `types.info<T>()` já implementados localmente) | rejeição explícita de campos não-`Copy` com diagnóstico dedicado, paridade de exportação/header C-ABI (`@Export`) e regressões diferenciais em Cranelift/C/Wasm/LLVM |
| SL_S-Core.1–4 | promoção freestanding delimitada, TrapCode e formatos fixos adicionais | núcleo sem host/heap implícito no alvo declarado; teste de objeto/opcode e tamanho; Q8.8/Q32.32 e intrínsecos de bits por recorte |
| A2 / effects / [RFC 0035](rfcs/0035-effect-system-polymorphism-and-capability-authority.md) | inferência/summaries e autoridade por contrato, separados da base de flags/anotações | [contrato de efeitos](arandu-effects-v0.1.md), propagação determinística, unknown conservador e enforcement independente |
| SL_S-Host.2–5 / RFC 0016 | Dir por capacidades, resolução segura, efeitos e VFS | testes adversariais de traversal/symlink/TOCTOU nos sistemas admitidos; canonicalização/ciclo não provam sandbox |
| SL_R / SL_P | hosts async e transporte de resultados, drop glue e matriz de paralelismo | sockets reactor Win/macOS e executor C conforme contrato; ownership de resultados não-Copy e benchmarks 1/2/4/8 workers |
| WIT / MOBILE / FFI | RFCs 0014/0015/0030 por recortes aceitos | layout/validação de buffers, lifetimes, erros explícitos, callbacks/threads e testes de consumidores; trap/abort fatal não é exceção recuperável no mesmo processo |

### 0.6.x — Ferramentas e cache

| IDs | Base atual | Próxima entrega / gate |
| --- | --- | --- |
| CACHE.1–4 / RFC 0019 | cache de pacotes por digest e cache CGU local com lock/GC | CAS global de compilação, target limpo e GC/LRU/cotas por contrato aceito, deduplicação e concorrência medidas |
| CACHE.5 | envelopes íntegros `.air/.amir/.ameta` com dumps textuais write-only | hidratação de IR só após schema/compatibilidade/IDs/invalidação, oráculo clean e benefício medido |
| E1 / REPL ([RFC 0036](rfcs/0036-typed-holes-and-integrated-semantic-tooling.md)) | JIT existente, sem REPL público | sessão, redefinição/estado/erros e saída de recursos documentados; nenhuma avaliação de programa inválido |
| E2 / DOC | `arandu doc` HTML/JSON/Markdown implementado | ampliar corpus/links/busca/acessibilidade conforme necessidade; não reimplementar gerador existente |
| E3 / bindgen ([RFC 0036](rfcs/0036-typed-holes-and-integrated-semantic-tooling.md)) | contratos ABI ainda restritos | headers/tipos suportados e roundtrip C com layout, ownership e erros explícitos |
| E4 / pacotes | lifecycle/lockfile/vendor/audit/verify implementados | registry/workspaces/mixed/build scripts só após contratos de identidade, integridade e trust; nome `pkg` não é objetivo por si só |
| E5 / linter ([RFC 0036](rfcs/0036-typed-holes-and-integrated-semantic-tooling.md)) | ownership/escape e diagnósticos existentes | lints opt-in com resultados reproduzíveis, poucos falsos positivos e replacements estruturados |

### 0.7.x a 1.0 — Convergência e estabilidade

0.7.x inventaria todas as APIs/comandos/alvos que serão estáveis, resolve
ambiguidades e anuncia deprecações; não deve abrir uma frente obrigatória por
cada RFC pendente. 0.8.x exercita consumidores e SDK público em longas sessões,
crash recovery, upgrades/rollback, fuzz e análise de recursos. 0.9.x congela o
escopo candidato, publica migração e usa novas RCs imutáveis para correções.

1.0 exige contrato explícito de compatibilidade de linguagem, stdlib, CLI,
manifest/lockfile, diagnósticos públicos e matriz suportada; documentação e
artefatos devem concordar. APIs Rust internas, HIR/AMIR e formato de cache não
se tornam estáveis por consequência. Desempenho tem budgets/workloads
publicados, sem promessas universais. Self-hosting, GPU, eBPF e stack científica
completa não bloqueiam esse contrato.

Depois de 1.0, a série 1.x mantém as promessas estáveis e publica a evolução
compatível. Uma quebra futura precisa de motivação, decisão e migração antes
de reservar uma fronteira incompatível; não se inventa hoje uma lista de
funcionalidades obrigatórias para 2.0.

## Núcleo CTFE integrado e evolução futura

| Gate | Maturidade atual | Pendência específica |
| --- | --- | --- |
| CT.0 — contrato/staging | `partial` na RFC; núcleo delimitado aprovado | definir/aceitar separadamente efeitos ampliados, reflexão e geração de código; não reabrir o núcleo implementado |
| CT.1 — alvo/layout | `done` no recorte de layout | validação `DataLayout`, LayoutEngine e identidade de alvo existem; ampliar bordas e distinguir layout conhecido de codegen suportado |
| CT.2 — VM pura | `done` no subconjunto admitido | CFG/chamadas/budgets/cancelamento, Copy/enums/arrays/strings e floats IEEE software; recursos runtime/closures não são admitidos |
| CT.3 — superfície | `done` no recorte público | raízes isoladas, retornos locais, seleção/iteração finita, globais, headers e argumentos calculados; expansão além do contrato requer desenho próprio |
| CT.4 — Salsa/editor | `partial` | `item_staged_typing`, raízes/cutoff, diagnósticos e editor conectados; falta campanha representativa de latência/recursos e paridade do playground |
| CT.5 — produto/release | `partial` com smoke nativo publicado | SDK 0.1.10 testou `comptime_core` nos três alvos; ampliar corpus real e validar playground/limitações, sem inferir aprovação da RFC inteira |

Contrato e regressões vivem em [comptime core](arandu-comptime-core-v0.1.md),
[ABI/layout](arandu-abi-layout-v0.1.md) e [RFC 0013](rfcs/0013-deterministic-ctfe-and-comptime-metaprogramming.md).
`mem.sizeOf<T>()`/`mem.alignOf<T>()`, `@sizeOf`/`@alignOf` e `types.info<T>()`
(C2, `std.core.types`) são existentes; `embed.bytes`, `embed.str`,
quote/splicing e atributos customizados permanecem propostas, não APIs liberadas
por esta revisão.

### Agregados e workload real

AGG.1 comprova/corrige lifetime e cleanup; AGG.2 otimiza LUTs imutáveis e cópias
após provar proveniência/imutabilidade; AGG.3 amplia retornos/views/suspensão
conforme ABI. Bugs reproduzidos são P0 independentemente da série que concentra
a expansão. Otimizações sem bug não impedem desenvolver HOT em paralelo.

Cranelift promove casos admitidos com orçamento de frame de 1 KiB; Wasm usa
16 KiB e uma shadow stack separada de rodata/heap. Valores maiores admitidos
usam scratch privado lazy/reutilizável. Serialização estática já existe; não
prova referência direta universal à rodata ou zero malloc do scanner Pypor.
Phis agregados em backedges, views emprestadas, retenção externa e suspensão
continuam excluídos de promoções sem prova. Não inserir frees incondicionais.

As medições históricas do Pypor e de agregados estão no contrato ABI: comparar
alocações/liberações, pico de RSS, estabilidade em loops, resultado e assembly
antes/depois. Contagem de malloc do processo não mede apenas LUT nem prova leak.

## Trilha incremental nativa — RFC 0011

| Marco | Estado | Limite atual / saída |
| --- | --- | --- |
| Fundação 0.1 | `done` | fingerprints/closure e artefato verificados, cutoff de trivia, chaves CGU canônicas, sidecars, reuse sem link e patch ELF fail-closed Linux; CLI ainda cria DB nova |
| Motor quente 0.2 | `done` (v0.2.0) | sessão viva, daemon fail-closed, patch em slots e equivalência clean em Linux x86-64 ELF; endurance de 1000 edições; matriz instalada Linux/macOS/Windows; p95 registrado sem host de referência; macOS/Windows com link completo |
| Instâncias 0.3 | `done` (Linux) / `partial` (macOS/Windows) | `INC.3a–e` ativos (corte por símbolo, composição incremental por arquivo, teto de memos, entrega CGU indexada) e `PLAT.1–3` implementados localmente (daemon Windows + patch in-place Mach-O arm64 e PE x64); falta validação nativa de `PLAT.2–3` em runners macOS arm64 e Windows x64 |

CAS remoto/distribuído e persistência de IR são decisões posteriores ao perfil
do caminho quente; nenhuma delas autoriza serializar o grafo Salsa.

## Otimização AMIR — estado e sequência

O `PassManager` executa transformações puras por função via `AnalysisManager`
cooperativo, separado da memoização Salsa. O0 não transforma; O1 itera SCCP →
VRA/bounds-check elim → deleção de laços → `memory_opt` escalar → DCE mark-sweep
→ SimplifyCFG. O DCE também remove stores a locais nunca observados e chamadas
sem uso a intrínsecos sem efeito, mas mantém todo índice dinâmico não provado:
o trap é observável mesmo sem uso do valor. A deleção de laços só remove laços
sem efeito cuja terminação é provada (`iv < limite` invariante, passo `+1`); um
laço sem prova, como `while true {}`, fica. Na `0.4.0-dev`, O2 coordena o
pipeline completo `OPT.1–7`: `LoopForest`, `PlaceAliasAnalysis`, `MemoryEffects`,
VRA/BCE, `inst_simplify` + DomTree GVN, `MemorySSA` + load forwarding/DSE
(restrito a escalares de registrador para preservar visões de slot de agregados
no Cranelift), LICM de memória e `GenGet`, PEA (`GenInsert` escalarizado,
materialização preguiçosa e promoção de pequenos `Alloc`/`ArenaAlloc`),
self-TCO com retornos/locais agregados e parâmetros seguros em ciclo
(`block_param_safe`), tree-shaking em `product_amir` e inliner calibrado (`INLINE_LEAF_BUDGET_O2 = 48` + desconto por argumento constante).
Alcance compartilhado de funções/drop/runtime existe (RFC 0027); promoção geral
de heap além de pequenos allocs limitados e recursão mútua continuam fora do
escopo atual.

### OPT.1–7 — Sequência executiva

O desenho técnico consolidado na [RFC 0033](rfcs/0033-amir-cooperative-optimization-place-provenance-and-memoryssa.md)
foi implementado na `0.4.0-dev` (com evidência local em Linux; promoção `gold`
aguarda gate de PR e runners multiplataforma).

| Etapa / dono | Estado atual | Escopo entregue e limites |
| --- | --- | --- |
| OPT.1 / pass manager | `done` (`0.4.0-dev`) | cache lazy (`AnalysisManager`) por função em `arandu_mir`, invalidação transitiva de CFG/dominadores/`LoopForest`/`PlaceAliasAnalysis`/`MemoryEffects`/`MemorySSA`, separação de scratch e estatísticas determinísticas de hit/rebuild/invalidation |
| OPT.2 / análises de loops e LICM | `done` (`0.4.0-dev`) | `LoopForest` reutilizável com nesting/latches/preheaders e tratamento conservador de CFG irredutível; LICM seguro de loads escalares e `GenGet` invariantes preservando traps/zero iterações/`Move`/efeitos |
| OPT.3 / memória | `done` (`0.4.0-dev`) | `PlaceAliasAnalysis` (proveniência, campos, índices, reborrows, globals, `Deref` conservador) e `MemoryEffects` unificados como análise memoizada |
| OPT.4 / dataflow | `done` (`0.4.0-dev`) | engine forward genérica em `arandu_mir::dataflow` e Value Range Analysis (VRA) aplicada à eliminação de bounds checks por domínio e join de arestas (`Goto`/`Branch`/`SwitchInt`/`Suspend`) |
| OPT.5 / canonicalização/GVN | `done` (`0.4.0-dev`) | `inst_simplify` puro e tipado (preserva overflow/traps e recusa simplificação não IEEE-754 de `NaN`/`-0.0`) + DomTree-preorder GVN com `ScopedExprTable` |
| OPT.6 / otimizações de memória | `done` (`0.4.0-dev`) | camada local (forwarding + DSE intra-bloco) + camada global via `MemorySSA` virtual com validator próprio e walker limitado; restrito a cargas de tipos escalares (`is_scalar_value_type`) para preservar snapshots de agregados no Cranelift |
| OPT.7 / TCO/alcance/escape | `done` (`0.4.0-dev`) | PEA flow-sensitivo para `GenInsert` + materialização tardia em ramos frios + promoção de pequenos `Alloc`/`ArenaAlloc` em O2; self-TCO para retornos/locais agregados/enums/options preservando `block_param_safe` nos parâmetros em ciclo e guards de borrow/drop/suspend; `prune_unreachable_program` no `product_amir` (`O2`/`Os`); inliner O2 com desconto de argumento constante; parâmetros agregados em ciclo, recursão mútua e escape interprocedural irrestrito continuam fora do escopo |

### Gates obrigatórios de correção e desempenho

- Validator após passes em testes/debug: IDs densos, dominância, parâmetros e
  argumentos de todas as arestas alinhados, ranges/statements e visitors coerentes.
- Regressões de diamonds, blocos mortos, loops aninhados/múltiplos latches,
  fluxo irredutível, traps, overflow, IEEE, Move/drop/borrow, calls/globals,
  corrotinas e repetição determinística.
- Oráculos O0/O1/O2/Os entre C/Cranelift/Wasm conforme o recorte; comparar
  saída, traps e efeitos, não apenas uma forma de IR ou um resultado entre dois
  backends que podem compartilhar o mesmo defeito.
- Medir por função/passe: CPU/parede/RSS, construções/hits, iterações,
  tamanho da IR/código, compile-time e runtime. Não alegar ausência de spill,
  heap, load/store ou custo com base só em número de blocos/linhas/clones.
- Nenhum passe vira default por uma fixture. O1 continua baseline e O2
  `experimental` até gate completo, corpus E2E e benefício representativo.

## Trilha da Stack Científica, Numérica e de Dados — RFC 0012

Trilha independente, fora da promessa do compilador 1.0; os recortes de biblioteca
presentes na árvore não tornam todo o ecossistema implementado. Esta trilha formaliza os marcos de maturidade para a infraestrutura oficial de
computação científica, tensores, processamento colunar analítico e modelagem
matemática, preservando o invariante de zero alocação oculta, `no_std` no core
e interoperabilidade nativa com o padrão Apache Arrow.

| Marco | Estado | Corpo funcional e critério de saída |
| --- | --- | --- |
| SCI.1 — Arandu Math v1 | `partial` | A árvore contém a fundação bidimensional atual (`ArrayView`/`ArrayViewMut`, `Matrix`, `StaticMatrix`, operações com destino e `ScratchArena`) e kernels escalares de referência. Ainda faltam o `Array<T, N, A>` N-dimensional, prova instrumentada de zero alocação, SIMD/fusão, GEMM bloqueado e conector BLAS. Esses itens permanecem gate de SCI.1; SCI.2 não deve começar sobre contratos provisórios. |
| SCI.2 — Arandu Data v1 | `planned` | Layout colunar compatível com Apache Arrow (`RecordBatch`, validity bitmaps de 1 bit por nulo, buffers contíguos de offsets para strings UTF-8). SoA explícito (`StructArray<T>` vs `Array<T>`). Interoperabilidade zero-copy bidirecional via Arrow C Data Interface (`ArrowArray`, `ArrowSchema`) com garantia de tipos para saneamento de buffers uninit antes da exportação. Leitores e escritores em streaming para CSV, Arrow IPC e Parquet. |
| SCI.3 — Arandu Compute | `planned` | Motor de consultas preguiçosas (*lazy query engine*). Representação de planos lógicos desacoplada com otimizador puro em pipeline: predicate pushdown, projection pushdown, slice pushdown e simplificação de expressões. Motor de execução física colunar em streaming chunked com controle estrito de RSS para datasets maiores que a memória RAM. |
| SCI.4 — Arandu Science | `planned` | Matrizes esparsas com ciclo de vida segregado: `CooBuilder` para construção dinâmica mutável e `CsrMatrix`/`CscMatrix`/`BsrMatrix` para computação imutável de alto desempenho. Algoritmos de grafos e redes complexas implementados via álgebra linear esparsa e semirings (padrão GraphBLAS: SpMV, SpGEMM). Transformada rápida de Fourier baseada no modelo de planos reutilizáveis (FFTW: `Plan.estimate` vs `Plan.measure`). Geradores de números pseudo-aleatórios counter-based (Philox) e PCG desacoplados de distribuições, sem estado global mutável e compatíveis com paralelismo determinístico. Solvers para EDOs e processamento digital de sinais. |

## IDE, LSP e playground

| ID | Estado | Próxima obrigação |
| --- | --- | --- |
| IDE.1 — sessão wasm | `planned` | sessão persistente de AnalysisHost, edições incrementais e budget reproduzível; hoje requests reconstruem estado |
| IDE.2 — recuperação por item | `partial` | CST/recovery e queries existentes; memoização granular do caminho recuperado sem diagnósticos duplicados e sem relaxar execução estrita |
| IDE.3 — ranking | `partial` na integração | DTO neutro e adapter LSP expõem sort/filter; comprovar a mesma ordem no cliente Monaco e LSP |
| IDE.4 — apresentação | `done` na engine | hover/completion/signature usam `arandu_ide`; preservar assinaturas/doc comments e testar paridade entre clientes |
| IDE.5 — typed holes / [RFC 0036](rfcs/0036-typed-holes-and-integrated-semantic-tooling.md) | `done` no recorte H1 | `todo` com `T102`, DTO estruturado no LSP (dica inline do goal e replacements), bloqueio de build/run/testes/CTFE e testes stdio E2E + Extension Host; holes avançados continuam proposta |
| IDE.6 — site/artefato web | `partial` | API/build wasm existentes; comprovar publicação reprodutível e integração do site na revisão que o publica, sem prometer tamanho fixo |

As etapas de engine acompanham 0.2/0.3 conforme dependências. Publicação no site
é evidência do repositório consumidor; um teste Rust não a substitui. Tokens
semânticos classificam; cores pertencem ao tema, com Extension Host em temas
claro/escuro/alto contraste e Unicode/UTF-16.

## Pesquisa e extensões condicionais

Nenhuma linha desta tabela cria um novo requisito de 0.2 ou de 1.0. Antes de
implementação: aceitar escopo, definir dependências e workload/oráculo, escolher
mantenedores e demonstrar isolamento do compilador padrão.

| Linha / RFC | Estado real | Pré-requisitos e prova |
| --- | --- | --- |
| SCI / 0012 | fundação 2D `partial`, demais camadas `planned` | sequência SCI.1→SCI.2→SCI.3/4 e bibliotecas independentes; não alegar tensor/SIMD/Arrow pronto |
| Freestanding / 0017 | core inicial `partial` | objetos sem host/runtime implícito e runners/alvos reais; fonte que compila no host não prova Cortex-M/RISC-V |
| eBPF / 0028 | `Draft`, sem backend | subconjunto/limites/target, emissão ELF/BTF e testes no verificador/kernel; OSSA não substitui aceitação do verificador |
| GPU/SPIR-V / 0029 | `Draft`, sem backend | address spaces, barreiras, disjunção entre invocações, layout/validação SPIR-V e runners; borrow local não é prova automática de data-race freedom global |
| FFI poliglota / 0030 | `Draft`; exportador C (`@Export`) implementado para escalares, aliases de largura definida (`int`/`uint`/`isize`/`usize`/`float`), ponteiros e `ref`, structs `@Repr("C")` por valor (com arrays de campo), fatias `{ptr,len}`, `str` como `AranduStr`, `Result<T, E>` como status + out-parameter e handles opacos com `@Destructor`, com classificador de ABI por alvo (SysV, Windows x64, AAPCS64, AAPCS32, RISC-V ILP32) e cabeçalho C gerado sem backend, derivado do alvo, com `_Static_assert` de tamanho/alinhamento/offset e namespace C reservado (`--emit=header`) | Buffers por runtime gerenciado, bindings Python/Node/Swift ou isolamento de processo para falhas fatais, sem prometer capturar abort; callbacks dependem de chamadas indiretas (T033), que pertencem à RFC 0032 |
| LLVM/MLIR / 0031 | `Draft`, lowering experimental direto AMIR→LLVM IR em `arandu_backend_llvm`, exposto por `emit-llvm`, `run -b llvm` e `build -b llvm` (host/`clang`); subconjunto escalar/agregados/SIMD/atômico/interp/Gen*; fuzz `synthesized-llvm` + EMI LLVM-ready | paridade/empacotamento/perfil e prova conservadora de alias; enums/ABI restante e MLIR/aceleradores são extensões separadas do tier LLVM |
| Closures/tipos/reflexão/effects — RFCs 0032/0034–0036 | `Draft`, sem aprovação integral | capturas, existenciais, capacidades e holes têm contratos propostos; preparação sintática e flags atuais não entregam ambientes de closure, witness tables ou sandbox |
| Otimização de pesquisa | proposta | e-graphs, monomorfização adaptativa, cache remoto e SIMD amplo só com benefício representativo medido |
| GenRef R1 / prova formal | pesquisa | manter R0 congelado, definir novo contrato para cross-thread/FFI e prova independente |
| HOST / BOOT | `planned`, pós-1.0 ou projeto independente | compilador escrito em Arandu, convergência em três estágios, bootstrap verificável e distribuição; não é condição para estabilidade da linguagem |

## Gates transversais e manutenção

- Preservar CST→AST→resolve→typeck→AMIR→backend e ownership de crates do AGENTS;
  I/O pertence aos drivers/inputs e Salsa apenas a `arandu_query`.
- IDs/queries/exports são determinísticos, snapshot não sobrevive a mutação na
  mesma thread; jobs são limitados/coalescidos e o canal de resultados LSP tem
  limite próprio. Pressão de publicação/escrita Salsa exige prova de endurance;
  resultados stale não podem ser publicados.
- Layout depende do alvo; validade em wasm32/i686 não publica um SDK nativo
  para esses alvos. Backends novos não mudam o contrato dos existentes.
- Toda correção semântica recebe regressão; números de desempenho vêm de
  workload/host/configuração e distinguem runtime, compile-time, alocações e RSS.
- Antes de promoção: sequência completa do AGENTS, S0 do PR, contrato de release,
  smokes nativos fora do checkout, SDK/VSIX e arquivo público exato; falha é
  registrada e bloqueia a candidata até diagnóstico/correção, sem mover tags.
- Atualizar estado, lacuna, owner e prova no mesmo PR. Propostas só mudam de
  status com decisão explícita; não inferir aceitação de um calendário.
- Evidência histórica permanece no Git/relatório datado. Campanhas encerradas
  são consolidadas em contratos e removidas; não manter uma segunda fila.

## Histórico desta consolidação

Em 2026-10-15/16, a revisão documental separou fases arquiteturais históricas de
versões de produto; reconciliou a distribuição 0.1.10, CTFE, agregados, async,
paralelismo, ferramentas e empacotamento; definiu etapas/gates de 0.2.x a 1.0 e
classificou RFCs novas como propostas. O histórico anterior de A1–A11, F1/F2,
S0–S3 e campanhas permanece recuperável no Git e nos contratos especializados.
