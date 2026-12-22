# RFC 0044: Contratos Nativos, Verificação Híbrida Determinística em Três Camadas e Evolução Comportamental

- **Número da RFC:** 0044
- **Título:** Contratos Nativos, Verificação Híbrida Determinística em Três Camadas e Evolução Comportamental
- **Autor(es):** Bruno Bispo dos Santos
- **Data de Início:** 2026-12-21
- **Status:** `Draft`
- **Área Principal:** `Frontend` / `Middle-end` / `Incrementalidade` / `Tooling`
- **Relaciona-se com:** RFCs 0005 (Salsa), 0007 (Modelo Semântico de Memória), 0013 (CTFE/`comptime`), 0019 (Cache Compartilhado), 0022 (`AranduSmith`), 0024 (Atributos Unificados), 0025 (`OptFuzz`), 0028 (eBPF), 0033 (Otimização Cooperativa AMIR), 0035 (Efeitos e Capacidades), 0036 (*Typed Holes*), 0039 (`ParkingLot`), 0041 (Harness v2 / SARIF), 0042 (`AstId` e Spans Relativos) e 0043 (Dual-Locus)
- **PR da RFC:** Pendente
- **Issue de Acompanhamento:** Pendente

---

## Fronteira de implementação e evidência

- **Revisão base:** `21c9faf4` (2026-12-21).
- **Status de implementação:** `Draft` — proposta arquitetural sem implementação de sintaxe de contratos, `arandu_verify`, `arandu_smt_driver`, códigos `V001..V008` ou `arandu semver-check`.
- **Precursores já existentes na árvore atual (inspecionados nesta revisão):**
  - Motor forward dataflow com análise de intervalos (`ValueRangeInfo`, `BranchRefiningDataflowAnalysis`, widening após `WIDEN_AFTER = 4`) em `crates/arandu_mir/src/dataflow.rs`.
  - Pass `BoundsCheckElimPass` (`OPT.4`, `GuardFact`) em `crates/arandu_mir/src/bounds_check_elim.rs` e pipeline em `crates/arandu_mir/src/pass_manager/pipeline.rs`.
  - Campo `in_bounds: bool` em `AmirProjection::Index` e `AmirRvalue::IndexAccess` (`crates/arandu_middle/src/amir/value.rs`), já consumido pelos 4 backends (Cranelift incluindo hash de CGU, C, LLVM e Wasm).
  - Envelope versionado de cache persistente `ARANCAS` endereçado por digest BLAKE3 em `crates/arandu_query/src/artifact_cache.rs`.
  - Pool de workers LSP com separação `Priority::Interactive` vs `Priority::Background` e coalescência por `JobKey` em `crates/arandu_lsp/src/pool.rs`.
  - Flags de efeito `EffectFlags` em `crates/arandu_middle/src/effects.rs` e regras reais de admissão pura na VM CTFE em `crates/arandu_mir/src/ctfe/vm/admission.rs`.
  - Oráculos diferenciais em `crates/arandu_fuzz_support/src/smith/oracle.rs` (`AranduSmith`, RFC 0022) e `crates/arandu_fuzz_support/src/opt_fuzz.rs` (`OptFuzz`, RFC 0025).
- **Snippets e comandos:** todos os exemplos de sintaxe (`requires`, `ensures`, `invariant`, `decreases`, `type Percent = u8 in 0..=100`, `@Verify(Silver)`, `@NoPanic`, `@Pure`, `@Spec`, `@Total`, `ghost`) e subcomandos (`arandu semver-check`, `arandu test --pbt`) são **ilustrativos**.
- **Ordem de versões e evidência de ganhos:** a sequência executiva de entregas pertence exclusivamente a [docs/arandu-compiler-roadmap-v0.1.md](../arandu-compiler-roadmap-v0.1.md). Percentuais de descarga pela Camada 1, ganhos de performance por elisão de checagens e latências no LSP dependem de benchmarks representativos futuros e não são apresentados como resultados medidos nesta árvore.

---

## 1. Resumo (Summary)

Esta RFC propõe adicionar **contratos nativos** (`requires`, `ensures`, `invariant`, `decreases`, tipos de intervalo e código `ghost`/`@Spec`) ao Arandu, apoiados por um **provador híbrido determinístico em três camadas** projetado especificamente para preservar os invariantes arquiteturais do compilador: *early-cutoff* granular no Salsa, queries *tracked* puras sem I/O, determinismo reprodutível byte a byte, paridade entre todos os backends (Cranelift, C, Wasm e LLVM) e ergonomia de linguagem de sistemas para produção.

As três camadas operam de forma complementar e gradual:

1. **Camada 0 — Contratos executáveis e verificação gradual (sempre disponível):** modos explícitos (`enforce`, `quick_enforce`, `observe`, `ignore`) inspirados no C++26 (P2900) e em *Gradual Verification*. Contratos **não provados estaticamente** nunca são rebaixados para `assume`/UB em builds de release.
2. **Camada 1 — Decisor interno puro (`arandu_verify`, dentro do Salsa):** escrito em Rust puro, zero I/O, zero dependências externas e latência sub-milissegundo (adequado ao caminho interativo do LSP). Semeia `requires`, `ensures` de *callees* e tipos de intervalo no `ValueRangeInfo` já existente em `arandu_mir`, somado a *Difference Logic* (ABCD sobre SSA) e domínio octogonal opcional para laços.
3. **Camada 2 — Driver SMT opcional, determinístico e isolado (`arandu_smt_driver`, fora do Salsa):** consome as *Verification Conditions* (VCs) canônicas emitidas pela query pura `item_verification_obligations`, consulta um cache persistente fino por VC no formato `ARANCAS` (BLAKE3) e despacha apenas as VCs residuais para um solver externo opcional (`z3`/`cvc5`) sob `rlimit` determinístico, seeds fixas, serialização canônica via `BTreeMap` e fragmento padrão sem quantificadores (`QF_BV` + `QF_LIA`).

Sobre esse núcleo emergem **quatro garantias com uma única anotação** (*"escreva o contrato uma vez"*): prova estática híbrida em níveis progressivos (Base → Silver/AoRTE → Gold → Platinum), elisão segura de checagens na AMIR para todos os backends, geração automática de *Property-Based Testing* (PBT) e fuzzing guiado por contratos (`AranduSmith` / Harness v2), e documentação viva no hover do LSP combinada a verificação de **SemVer comportamental** (`arandu semver-check`).

```mermaid
flowchart TD
    SRC["Codigo Arandu com requires / ensures / invariant"] --> FE["CST Rowan -> AST -> Resolve (headers) -> Typeck"]
    FE --> SURF["Salsa: item_contract_surface (hash-estavel, sem spans)"]
    FE --> AMIR["Lowering HIR -> AMIR (SSA/OSSA + Assume/Assert + Ghost)"]

    SURF -->|"Early-cutoff: corpo de f() nao invalida callers"| VC
    AMIR --> VC["Salsa Query Pura: item_verification_obligations (arandu_verify)"]

    VC --> L1["Camada 1: Decisor Interno Puro (Rust, sem I/O, deterministico)"]

    L1 -->|"Provado"| OPT["AMIR: marca in_bounds=true / elide checks / apaga Ghost"]
    L1 -->|"Residual"| SMTD{"SMT ativo? (CLI / LSP background)"}

    SMTD -->|"Nao (dev rapido / interativo)"| L0["Camada 0: Fallback Runtime Gradual (Branch -> Trap)"]
    SMTD -->|"Sim"| CACHE["arandu_smt_driver (fora do Salsa): Cache ARANCAS por VC"]

    CACHE -->|"Cache hit"| VERDICT["Veredito deterministico (Valid / Counterexample / Unknown)"]
    CACHE -->|"Cache miss"| SMT["Z3 / cvc5 via SMT-LIB2 canonico (QF_BV + QF_LIA, rlimit fixo)"]
    SMT -->|"Grava ARANCAS"| VERDICT

    VERDICT -->|"Valid"| OPT
    VERDICT -->|"Counterexample"| DIAG["Diagnostico Miette / LSP (V001..V008) com contraexemplo"]
    VERDICT -->|"Unknown (rlimit)"| L0

    OPT --> BE["Backends: Cranelift / C / Wasm / LLVM"]
```

---

## 2. Motivação (Motivation)

### 2.1 A lacuna nas linguagens de sistemas mainstream
As linguagens de sistemas mais usadas hoje deixam um vão entre segurança de memória e correção lógica:
- **Rust, Zig, Go e Swift** não possuem contratos formais verificados nativamente no compilador: pré-condições de fronteiras `unsafe`/FFI vivem em comentários `// SAFETY:` não checados; ferramentas como `cargo-semver-checks` detectam apenas quebras sintáticas de assinatura (não mudanças comportamentais); atributos como `#[no_panic]` dependem de hacks frágeis de otimização/linker em release.
- Ferramentas externas de verificação (Verus, Prusti, Creusot, Kani, Flux) exigem instalar e manter um pipeline separado do compilador do dia a dia e do LSP.

### 2.2 Lições práticas do Rattle/AnTT (`anthropics/rattle`)
A inspeção direta do repositório do **Rattle** (research preview publicado em dezembro de 2026) revelou trade-offs concretos que não devem ser reproduzidos em um compilador incremental de produção:
- **Duas linguagens e TCB gigante:** contratos, especificações e provas vivem em uma segunda linguagem (AnTT, assistente de provas em teoria de tipos cúbica com ~500k LOC), além de ~3,2M linhas em `rattle/compiler` e bootstrap de 4–6 horas, restrito a x86-64 Linux.
- **Incrementalidade desconectada da verificação:** a meta de `<100ms edit→binary` vale apenas no modo `--unproved` (sem provas nem garantia de segurança de memória). O modo provado reprova a crate inteira no Bazel com diretórios `.cache` vazios, porque **21 dos 31 casos históricos de provas falsas de `⊥` no AnTT vieram do cache**.
- **Adoção "tudo ou nada" sem fallback:** contratos nunca executam em runtime e checagens de bounds/overflow são omitidas por padrão em código não provado.

### 2.3 Por que o Arandu está em posição privilegiada
A arquitetura atual do Arandu já resolve os pré-requisitos mais caros de um verificador prático:
- **Ownership/OSSA + Dual-Locus (RFC 0007 / 0043):** elimina ~80% do trabalho de *framing* de memória; o verificador raciocina apenas sobre **valores** em código seguro (lição de Verus, Prusti, Creusot e Rattle).
- **AMIR unificada com `in_bounds: bool`:** uma única elisão provada na AMIR beneficia simultaneamente Cranelift, C, Wasm e LLVM.
- **Salsa + `AstId` + `ARANCAS` (RFC 0005 / 0042):** fornece *early-cutoff* por item e cache endereçado por conteúdo para resultados de verificação.
- **`AranduSmith` e `OptFuzz` (RFC 0022 / 0025):** oferecem oráculos contínuos para auditar a *soundness* do próprio provador.

### 2.4 Consequência de não adotar esta proposta
Sem contratos nativos verificáveis, o Arandu continuaria dependendo apenas de comentários informais em `unsafe`/FFI, testes manuais para invariantes críticos, checagens de bounds/divisão repetidas em laços quentes e revisões humanas lentas sobre código gerado por humanos ou agentes de IA.

---

## 3. Explicação em Nível de Guia (Guide-Level Explanation)

> Os trechos de código e comandos desta seção são **ilustrativos** da experiência proposta.

### 3.1 Contratos em assinaturas, tipos de intervalo e *prophecies* (`.old`/`.new`)

```arandu
// Exemplo ilustrativo: tipos de intervalo, contratos em assinatura e @NoPanic
type Percent = u8 in 0..=100

@NoPanic
func sliceGet<T>(s: ref [T], i: usize): ref T
    requires i < s.len()
    ensures result == s[i]
{
    // A Camada 1 prova i < s.len() e marca in_bounds = true na AMIR.
    return s[i]
}

// Prophecies (.old / .new) para mut ref: sem expor separation logic
func incrementCapped(x: mut ref u32, limit: u32): void
    requires x.old <= limit
    ensures x.new <= limit && x.new >= x.old
{
    if *x < limit {
        *x = *x + 1
    }
}
```

### 3.2 Invariantes de laço, terminação e código `@Spec`

```arandu
// Exemplo ilustrativo: invariante de laco, medida decreases e @Spec puro
@Spec
func isSorted(arr: ref [i64]): bool {
    // Expressao pura/ghost usada apenas em especificacao (apagada em runtime)
    return forall i in 0..arr.len() - 1 => arr[i] <= arr[i + 1]
}

func binarySearch(arr: ref [i64], target: i64): Option<usize>
    requires isSorted(arr)
    ensures match result {
        Option.Some(idx) => idx < arr.len() && arr[idx] == target
        Option.None => true
    }
{
    let mut lo: usize = 0
    let mut hi: usize = arr.len()
    while lo < hi
        invariant lo <= hi && hi <= arr.len()
        decreases hi - lo
    {
        let mid = lo + (hi - lo) / 2
        if arr[mid] == target {
            return Option.Some(mid)
        } else if arr[mid] < target {
            lo = mid + 1
        } else {
            hi = mid
        }
    }
    return Option.None
}
```

### 3.3 Isolamento de `unsafe` por bloco com contrato local
Em vez de exigir verificação manual de toda a função quando existe apenas um trecho com ponteiros brutos ou FFI, o bloco `unsafe` pode declarar um contrato local (inspirado no isolamento por bloco rotulado do Rattle):

```arandu
// Exemplo ilustrativo: bloco unsafe com contrato local
func copyBytes(dst: mut ref [u8], src: ref [u8]): void
    requires dst.len() >= src.len()
{
    'raw_copy: unsafe
        requires dst.len() >= src.len()
        ensures sliceEq(dst[0..src.len()], src)
    {
        // Trecho de ponteiro bruto auditado/verificado isoladamente
    }
}
```

### 3.4 Níveis progressivos de garantia (inspirado no SPARK)

| Nível | Atributo / Perfil | O que exige do autor | O que o compilador garante |
| :---: | :--- | :--- | :--- |
| **1** | Base (padrão atual) | Nenhuma anotação extra | Segurança de memória (OSSA + Dual-Locus/GenRef) e inicialização definida. |
| **2** | `@Verify(Silver)` (AoRTE) | Tipos de intervalo e `requires` nas fronteiras | **Ausência provada de erros de runtime**: sem OOB, divisão por zero, overflow não-intencional, shift inválido ou panic implícito. |
| **3** | `@Verify(Gold)` | `requires`/`ensures`/`invariant` em módulos críticos | Invariantes de segurança, domínio, fronteiras `unsafe`/FFI e ordem de locks. |
| **4** | `@Verify(Platinum)` | `@Pure`, `@Spec`, `ghost`, `@Total` e SMT opcional | Correção funcional completa e terminação. |

### 3.5 Modos de avaliação em runtime (verificação gradual)
Seguindo a separação sintaxe vs. semântica do C++26 (P2900):
- **`enforce`** (padrão sugerido em debug/testes): avalia cláusulas executáveis e dispara `TrapKind::ContractViolation`.
- **`quick_enforce`**: checa e aborta imediatamente com overhead mínimo (hardening em release).
- **`observe`**: registra a violação via hook sem abortar (rollout seguro em produção).
- **`ignore`**: omite a checagem em runtime **sem transformar o contrato em `assume`**.

### 3.6 Diagnóstico Miette ilustrativo com contraexemplo

```text
V001 (https://github.com/arandu-lang/arandu/blob/main/docs/errors/V001.md)

  × precondition `i < s.len()` could not be proven
   ┌─[src/buf.aru:12:12]
11 │ func readAt(s: ref [u8], i: usize): u8 {
12 │     return sliceGet(s, i)
   ·            ^^^^^^^^^^^^^^
   ·            └── required by `sliceGet`: `requires i < s.len()`
   └────
  note: counterexample: s.len() = 3, i = 3
  note: known facts here: s.len() >= 0, i >= 0
  help: guard the call with `if i < s.len()` or add `requires i < s.len()` to `readAt`
```

### 3.7 Uma anotação, quatro garantias
1. **Prova estática híbrida** (Camada 1 instantânea + Camada 2 SMT opcional).
2. **Elisão segura de checagens na AMIR** para Cranelift, C, Wasm e LLVM.
3. **PBT e fuzzing derivados automaticamente** (`arandu test --pbt` sintetiza entradas que satisfazem `requires` e testa `ensures`, reutilizando `AranduSmith` e Harness v2 quando o SMT retorna `Unknown` ou há FFI/floats).
4. **Documentação viva e SemVer comportamental:** `SymbolPresentation` exibe contratos no hover/signature help do LSP e no `arandu doc`, enquanto `arandu semver-check` verifica subtipagem comportamental (Liskov & Wing) entre versões:
   - `requires` mais forte ($P_{\text{old}} \not\Rightarrow P_{\text{new}}$) = **breaking change (Major)**.
   - `ensures` mais fraco ($Q_{\text{new}} \not\Rightarrow Q_{\text{old}}$) = **breaking change (Major)**.
   - Novo efeito declarado (RFC 0035) = **breaking change (Major)**.

---

## 4. Explicação em Nível de Referência (Reference-Level Explanation)

### 4.1 Impacto no Pipeline

- **Lexer / Gramática / CST / AST:**
  - Preferir **keywords contextuais** (`requires`, `ensures`, `invariant`, `decreases`, `ghost`, `prove`) — como já adotado em `crates/arandu_parser/src/syntax/build/items.rs` para `from`, `union` e `static` — preservando `size_of::<Token>() == 12` e `size_of::<TokenKind>() == 2` (`crates/arandu_lexer/src/token/mod.rs`) e evitando quebrar identificadores existentes.
  - Atualizar `arandu-grammar-v0.6.ebnf` (`func_decl`, `func_signature`, `extern_member`, `while`/`for`).
  - **Invariante crítica de paridade:** o `arandu_parser` mantém dois caminhos (`crates/arandu_parser/src/syntax/hand/func.rs` — hand-lowerer CST — e `crates/arandu_parser/src/parser/decl/functions.rs` — fallback *recursive-descent*). Ambos devem ser atualizados em paridade estrita, além de `crates/arandu_parser/src/ast/decl.rs`, `stmt.rs`, `shift.rs` (RFC 0042) e `arandu_fmt`.
  - `find_top_level_item_spans` (`syntax/build/items.rs`) é *brace-depth aware*: cláusulas `requires`/`ensures` em assinatura não devem abrir blocos ambíguos antes do corpo da função.

- **Resolução de Nomes (`arandu_resolve`):**
  - Contratos de assinatura (`requires`/`ensures`) pertencem ao *header* do item e são resolvidos em `crates/arandu_resolve/src/name_resolution/headers.rs`, reaproveitando os `SymbolId` dos parâmetros já alocados antes dos locais de corpo.
  - O binding implícito `result` (e referências `.old`/`.new`) deve ser alocado em fronteira estável de header para nunca deslocar `SymbolId`s do corpo.
  - Locais/blocos `ghost` no corpo são resolvidos em `bodies.rs` com barreira estática impedindo leitura por código executável (`V007`).

- **Inferência de Tipos e Pureza Real (`arandu_typeck`):**
  - **Pré-requisito obrigatório:** hoje, `EffectFlags::PURE` (`crates/arandu_middle/src/effects.rs`) não impede mutação via `mut ref`, `static mut` ou não-determinismo, e `crates/arandu_typeck/src/type_checker/check/func.rs` só valida efeitos em funções anotadas com `@Effects(...)`. Expressões de contrato **não** podem confiar apenas nessa flag.
  - Criar um verificador dedicado de pureza para contratos reutilizando as regras reais de admissão da VM CTFE (`crates/arandu_mir/src/ctfe/vm/admission.rs`), barrando `mut ref`, `static mut`, FFI, alocação heap observável e chamadas não-puras (`V006`).
  - Exportar metadados de contrato em `TypeInfo::importable_view` e fechá-los em `close_over` (`crates/arandu_typeck/src/type_checker/info/importable.rs`).

- **HIR / AMIR e Paridade Multi-Backend (`arandu_middle`, `arandu_mir`, backends):**
  - Adicionar `TrapKind::ContractViolation` em `crates/arandu_middle/src/amir/stmt.rs` (preservando o contrato de trap estático uniforme nos backends).
  - Introduzir instruções/terminadores temporários `Assume(cond)` / `Assert(cond, TrapKind)` e marcação de código `ghost` **antes** da elisão; atualizar obrigatoriamente os visitors compartilhados (`crates/arandu_middle/src/amir/visit.rs`), o validador (`crates/arandu_middle/src/amir_validate.rs`), o verificador SSA (`crates/arandu_mir/src/verify.rs`) e `crates/arandu_query/src/stable_hash/nodes/`.
  - Semear fatos de `requires`, tipos de intervalo e `ensures` de *callees* em `ValueRangeInfo` (`crates/arandu_mir/src/dataflow.rs`) e estender `GuardFact` em `crates/arandu_mir/src/bounds_check_elim.rs` com *Difference Logic* (ABCD sobre SSA) e domínio octogonal opcional para laços.
  - Quando uma obrigação é provada, a AMIR marca `in_bounds = true` (já existente em `crates/arandu_middle/src/amir/value.rs` e consumido por Cranelift — inclusive hash de CGU —, C, LLVM e Wasm; padrão análogo pode ser estendido para divisão/cast/null checks). Em seguida, `Assume` e código `ghost` são apagados (`Nop` + DCE) **antes** do codegen.
  - **Paridade `O0`/`O1`/`O2` e CTFE:** otimizações só removem checagens provadamente redundantes; a semântica observável de traps permanece idêntica em CTFE e em todos os níveis de otimização.

### 4.2 Aritmética *Wrapping* e Soundness de Bitvectors
Conforme documentado em `crates/arandu_mir/src/bounds_check_elim.rs`, as operações inteiras `+`, `-` e `*` fazem *wrapping* no Arandu. Traduzir inteiros de máquina diretamente para `QF_LIA` (inteiros matemáticos sem overflow) seria **unsound**. Portanto:
- **Inteiros de máquina** (`i8..i64`, `u8..u64`, `int`, `uint`, `isize`, `usize`, respeitando `TargetInfo`) são modelados como **bitvectors (`QF_BV`)** no SMT-LIB2.
- `QF_LIA` só é usado quando o subconjunto for acompanhado de obrigações explícitas de ausência de overflow, ou para um eventual tipo `ghost int` matemático exclusivo de especificações.

### 4.3 Salsa, *Early-Cutoff* e Cache Persistente por VC (`ARANCAS`)
- **`item_contract_surface(db, file, item_sym) -> HashEq<ContractSurface>`:** extrai e normaliza apenas os `requires`/`ensures`/invariantes de tipo da superfície pública (sem spans absolutos, usando `SymbolId` e tipos canônicos de `declaration_signatures`). Seu hash entra em `declaration_surface_hash` (`crates/arandu_query/src/stable_hash/typeck.rs`). **Editar o corpo de `f()` nunca altera `item_contract_surface(f)`, preservando *early-cutoff* total nos chamadores.**
- **`item_verification_obligations(db, file, item_sym) -> HashEq<VerificationObligations>`:** query Salsa **pura** (zero I/O, respeitando `QueryCancellationToken`). Depende apenas da AMIR/HIR do próprio item, de `item_contract_surface` dos *callees* (nunca de seus corpos), de `TargetConfig` e de `VerifyConfig` (`#[salsa::input]`, análogo a `CtfeConfig`). Executa a Camada 1 (`arandu_verify`) e devolve (a) fatos provados para elisão na AMIR e (b) VCs residuais serializadas em SMT-LIB2 canônico.
- **Cache persistente fora do Salsa (`ARANCAS`):** reutiliza `crates/arandu_query/src/artifact_cache.rs` com um novo `CompilerArtifactKind::Proof`. A chave é `BLAKE3(canonical_vc_smt2 || target_config || solver_id_version || rlimit)`. Por ser endereçado por **VC individual** (Leino & Wüstholz, *CAV 2015*), adicionar um `assert` no meio de uma função não invalida VCs irmãs inalteradas. A leitura e publicação em disco pertencem exclusivamente ao driver (`arandu_cli` / worker do `arandu_lsp`).

### 4.4 Protocolo de Determinismo SMT (Anti-*Mariposa*)
Para eliminar a instabilidade empírica de solvers SMT documentada em *Mariposa* (Zhou et al., *FMCAD 2023*):
- **Proibido *wall-clock timeout*:** usar exclusivamente limites determinísticos de recursos (`rlimit` no Z3 / step limit no cvc5).
- **Seeds fixas e versão pinada:** `smt.random_seed=0`, `sat.random_seed=0` e versão exata do solver embutida na chave do `ARANCAS`.
- **Serialização 100% canônica:** símbolos nomeados por `SymbolId`/índice SSA e coleções ordenadas (`BTreeMap`/`BTreeSet`, jamais `HashMap`). Renomear variáveis locais ou reordenar declarações não relacionadas gera exatamente o mesmo SMT-LIB2.
- **Fragmento decidível sem quantificadores por padrão (`QF_BV` + `QF_LIA`):** previne *matching loops* e *proof brittleness* (lição de Flux e Liquid Haskell).
- **Isolamento de contexto por VC:** cada consulta recebe apenas os fatos relevantes do caminho/função (nunca o módulo inteiro — lição de Verus, *SOSP 2024*).

### 4.5 Família de Diagnósticos `V001..V008`
Exige entrada em `DiagCode` (`crates/arandu_diagnostics/src/codes.rs`), mapeamento, catálogo em `docs/diagnostics/SPEC.md`, atualização do `AGENTS.md` e documentação em inglês em `docs/errors/V*.md` (bijeção obrigatória verificada por `xtask check-diag-docs`):

| Código | Variante proposta | Significado |
| :---: | :--- | :--- |
| `V001` | `PreconditionNotProven` | Chamada não satisfaz cláusula `requires` do *callee*. |
| `V002` | `PostconditionNotProven` | Retorno da função não satisfaz cláusula `ensures`. |
| `V003` | `LoopInvariantNotEstablished` | Cláusula `invariant` não vale na entrada do laço. |
| `V004` | `LoopInvariantNotPreserved` | Cláusula `invariant` não é preservada após uma iteração. |
| `V005` | `StaticAssertionFailed` | `assert`/`prove` estático ou obrigação AoRTE não provada. |
| `V006` | `ImpureContractExpression` | Expressão de contrato viola pureza/efeitos permitidos. |
| `V007` | `GhostValueInRuntime` | Código executável tenta ler valor ou função `ghost`/`@Spec`. |
| `V008` | `SolverResourceLimit` | Solver atingiu `rlimit`/fuel (`Unknown`); cai para fallback gradual. |

Contraexemplos do SMT são anexados como `notes` e `labels` estruturados no `Diagnostic` (sem expor `Debug` de IR ou `SymbolId`).

### 4.6 LSP / IDE (`arandu_lsp` e `arandu_ide`)
- **Separação interativo vs. amplo:** a Camada 1 roda em `item_ide_diagnostics` (`crates/arandu_query/src/dataflow.rs`) com resposta rápida durante edição. A Camada 2 (SMT) é trabalho amplo: ganha `JobKey::Verification(DocumentId)` em `crates/arandu_lsp/src/pool.rs`, com `Priority::Background`, disparado apenas após idle/save, com `$/progress` e cancelamento cooperativo.
- **Prevenção de deadlock no Salsa:** o worker extrai as VCs (*owned*) do `AnalysisSnapshot` e executa obrigatoriamente `drop(snap)` **antes** de invocar o processo externo do solver, garantindo que `set_text` na thread principal nunca fique bloqueado.
- **Apresentação compartilhada:** estender `SymbolPresentation` (`crates/arandu_ide/src/presentation.rs`) com `contracts: Vec<String>` exibe contratos automaticamente em hover, completion e signature help. Quick fixes usam `CodeReplacement` estruturado (nunca parseiam texto de mensagem).

### 4.7 Oráculos de Fuzzing (`AranduSmith` e `OptFuzz`)
- **Soundness Oracle (`crates/arandu_fuzz_support/src/smith/oracle.rs`):** programas aleatórios com contratos compilados em modo verificado e em modo `enforce`. Qualquer programa declarado `Valid` pelo provador que dispare `TrapKind::ContractViolation` em qualquer backend expõe um bug de *soundness* no provador.
- **Counterexample Oracle:** entradas de contraexemplo emitidas pelo SMT devem disparar o trap correspondente ao rodar em modo `enforce`.
- **`OptFuzzPolicy::ContractBoundsPolicy` (`crates/arandu_fuzz_support/src/opt_fuzz.rs`):** compara `O0` (checks mantidos) vs. `O2` (checks elididos via `in_bounds: true`), validando equivalência observável e métricas no `RemarkCollector`.

### 4.8 Ownership de Crates (`check-architecture`) e `deny.toml`
- **`arandu_verify` (puro):** adicionado a `PURE_CRATES` e `PHASE_CRATES` em `xtask/src/architecture.rs`. Depende apenas de `arandu_base`, `arandu_diagnostics`, `arandu_middle` e `arandu_mir`. **Não** entra como dependência de `arandu_mir` nem de backends (mantendo o grafo transitivo dos backends enxuto).
- **`arandu_smt_driver` (infraestrutura/driver):** adicionado a `DOWNSTREAM_CRATES`, consumido apenas por `arandu_cli` e `arandu_lsp`. Invoca binário externo opcional (`z3`/`cvc5`) via SMT-LIB2 stdin/stdout. Benefícios: zero dependências C++/CMake no build padrão, compatibilidade integral com `arandu_web` (Wasm) e respeito estrito a `deny.toml` (que permite apenas `MIT`, `Apache-2.0`, `Apache-2.0 WITH LLVM-exception` e `Zlib` — evitando problemas de licença caso `cvc5`/`BSD-3-Clause` fosse linkado como crate).

### 4.9 Casos Limítrofes e Recuperação
- Contratos sintaticamente inválidos, impuros (`V006`) ou com acesso `ghost` indevido (`V007`) recuperam com diagnóstico sem `panic!`/`unwrap`.
- `Unknown` por `rlimit` (`V008`) nunca causa UB nem impede fallback em modo gradual; em `@Verify(Silver)`/`@Verify(Gold)` estrito, falha deterministicamente até que o usuário forneça invariante/asserção auxiliar.

---

## 5. Invariantes de Arquitetura e Desvantagens (Drawbacks & Invariants)

### 5.1 Preservação dos Invariantes do `AGENTS.md`
- **Pipeline unidirecional e sem re-parse:** contratos vivem na mesma CST Rowan → AST → `resolve` → `typeck` → `lower_amir` → backend; `arandu_verify` não alcança o frontend nem backends, e backends não conhecem `arandu_verify` nem SMT.
- **Execução Salsa exclusiva em `arandu_query`:** `arandu_verify` é biblioteca pura; `arandu_smt_driver` roda fora de queries *tracked*.
- **Queries puras, determinísticas e sem I/O:** nenhum `std::process::Command` ou `fs::read` entra em queries Salsa; cache persistente `ARANCAS` é lido/publicado apenas pelo driver.
- **Early-cutoff de `exported_symbols` / `item_contract_surface`:** editar o corpo de uma função não invalida a verificação de nenhum importador enquanto sua superfície de contrato não mudar.
- **`SymbolId` composto e `FileId` monotônico:** símbolos em contratos e nomes SMT-LIB2 derivam de `SymbolId` estável; spans absolutos ficam fora do hash de superfície.
- **Dominância SSA/OSSA e layout dependente de `TargetInfo`:** `Assume`/`Assert` respeitam visitors compartilhados; `QF_BV` usa larguras de `DataLayout`/`TargetInfo`, jamais assumindo `int` ou ponteiro do host.

### 5.2 Custos e Riscos Conhecidos

| Risco / Custo | Evidência / Origem | Mitigação obrigatória |
| :--- | :--- | :--- |
| **Instabilidade de provas SMT (*flakiness*)** | *Mariposa* (FMCAD'23); Verus (SOSP'24) | `QF_BV`/`QF_LIA` sem quantificadores, `rlimit`, seeds fixas, `BTreeMap`, isolamento por VC. |
| **Unsoundness por aritmética *wrapping*** | `crates/arandu_mir/src/bounds_check_elim.rs` | Modelagem `QF_BV` para inteiros de máquina; `ghost int` separado. |
| **`EffectFlags::PURE` insuficiente hoje** | `crates/arandu_typeck/src/type_checker/check/func.rs` | Verificador real de pureza reutilizando `ctfe/vm/admission.rs`. |
| **Cache stale gerando falsas provas** | Rattle/AnTT (21/31 bugs de `⊥` via cache) | `ARANCAS` imutável endereçado por conteúdo (`BLAKE3` da VC + versão do solver + `rlimit` + `TargetConfig`). |
| **Deadlock / lentidão no LSP** | `AGENTS.md`; `arandu_lsp/src/diagnostics.rs` | Camada 1 interativa; Camada 2 em `JobKey::Verification` background com `drop(snap)` obrigatório. |
| **UB silencioso por `assume` em release** | Debate C++26 P2900; *Alive2* (PLDI'21) | Proibir rebaixar contrato não-provado para `assume`; fallback é sempre `enforce`/`quick_enforce` ou `ignore` neutro. |
| **Divergência entre os 2 parsers** | `syntax/hand/func.rs` vs `parser/decl/functions.rs` | Testes dourados e fuzz de paridade CST ↔ RD para todas as cláusulas. |
| **Poluição visual de assinaturas** | Experiência Dafny/Verus | Cláusulas concisas, inferência pela Camada 1 e adoção opt-in por nível (Silver/Gold). |

---

## 6. Racional e Alternativas (Rationale & Alternatives)

| Alternativa considerada | Motivo da rejeição |
| :--- | :--- |
| **Assistente de provas dependente/cúbico próprio (estilo Rattle/AnTT)** | Exige duas linguagens, TCB de centenas de milhares de linhas, bootstrap de horas e quebra a experiência incremental unificada. |
| **Embutir Z3/cvc5 dentro de queries Salsa (via FFI `z3-sys`)** | Viola pureza/zero-I/O das queries, infla o build padrão com C++/CMake, quebra portabilidade `arandu_web` e complica licenciamento em `deny.toml`. |
| **Contratos não verificados / *trusted* (estilo Kotlin)** | Um contrato incorreto corrompe a solidez do sistema de tipos e das otimizações. |
| **Tratar `ignore` em release como `assume` (UB)** | Permite *time-travel UB* e remoção de código defensivo quando um contrato não provado falha em produção. |
| **Ferramenta externa separada do compilador** | Desconecta contratos do Salsa, da elisão multi-backend na AMIR, dos diagnósticos Miette e do hover do LSP. |

A arquitetura em **3 camadas** (`Camada 0` gradual + `Camada 1` pura no Salsa + `Camada 2` SMT opcional fora do Salsa) maximiza o retorno prático mantendo o compilador leve, portátil e determinístico.

---

## 7. Arte Prévia (Prior Art)

- **Rattle / AnTT** (`anthropics/rattle`, dez/2026): contratos em teoria de tipos cúbica, `.old`/`.new` (*prophecies*), isolamento de blocos `unsafe` e limites por passos (sem SMT externo).
- **Verus** (Lattuada et al., *OOPSLA 2023* e *SOSP 2024*): *linear ghost types*, separação `spec`/`proof`/`exec` e isolamento de contexto SMT (`assert_by`, `opaque`/`reveal`).
- **Flux** (Lehmann, Geller, Vazou & Jhala, *PLDI 2023*): *Liquid Types* para Rust sobre `QF_LIA` acoplados a ownership/borrowing.
- **Creusot** (Denis, Jourdan & Marché, *ICFEM 2022*): verificação modular de Rust com *prophecies* (`^x`).
- **Prusti** (Astrauskas et al., *OOPSLA 2019*): derivação automática de permissões de memória a partir de ownership/borrowck.
- **SPARK / GNATprove** (Hoang, Moy, Wallenburg & Chapman, *STTT 2015*): níveis progressivos *Stone* → *Bronze* → *Silver* (AoRTE) → *Gold* → *Platinum*.
- **Dafny** (Leino, *LPAR 2010*; Leino & Wüstholz, *CAV 2015*): verificação *auto-active*, `decreases` e cache fino por VC.
- **F\* / Low\*** (Swamy et al., *POPL 2016*; Protzenko et al., *ICFP 2017*): *fuel* controlado e `.hints` com *unsat cores*.
- **Liquid Haskell** (Vazou et al., *ICFP 2014*): refinamentos sobre núcleo decidível sem quantificadores.
- **Mariposa** (Zhou et al., *FMCAD 2023*): medição empírica da instabilidade de SMT e boas práticas de determinismo.
- **ABCD** (Bodik, Gupta & Sarkar, *PLDI 2000*): eliminação de *bounds checks* sobre SSA estendida em tempo quase linear.
- **Domínio Octogonal** (Miné, *HOSC 2006*): invariantes relacionais $\pm x \pm y \le c$ em tempo polinomial.
- **Alive2 / VeriISLE** (Lopes et al., *PLDI 2021*; VanHattum et al., *ASPLOS 2024*): validação de tradução via SMT para otimizações e seleção de instruções.
- **Gradual Verification & C++26 P2900** (Bader, Aldrich & Tanter, *VMCAI 2018*; DiVincenzo et al., *OOPSLA 2022*; WG21 P2900): modos `enforce`/`quick_enforce`/`observe`/`ignore` e checagens residuais.
- **Subtipagem comportamental** (Liskov & Wing, *TOPLAS 1994*): base formal do `arandu semver-check`.
- **LLMs e verificação** (*AutoVerus*, Yang et al., *OOPSLA 2025*; *Laurel*, Mugnier et al., *OOPSLA 2025*; *Clover*, Sun et al., *SAIV 2024*): feedback rápido, localizado e estruturado destrava geração automática de invariantes e provas.

---

## 8. Questões em Aberto (Unresolved Questions)

1. **Forma sintática definitiva:** adotar keywords contextuais (`requires`/`ensures`/`invariant`) após `where` ou a forma unificada de atributos `@Requires(...)`/`@Ensures(...)` (RFC 0002 / 0024)?
2. **Aritmética em contratos:** expor um tipo `ghost int` matemático separado dos inteiros *wrapping* de máquina ou manter apenas inteiros de máquina modelados em `QF_BV` na primeira entrega?
3. **Política de quantificadores (`forall`/`exists`):** manter quantificadores restritos a especificações `@Spec`/PBT inicialmente ou habilitar opt-in com *triggers* explícitos e *fuel* determinístico?
4. **Modo runtime padrão por perfil:** `enforce` em `dev`/`test` e `ignore` (neutro, sem `assume`) ou `quick_enforce` opt-in em `release`?
5. **Experiência em `arandu_web` (Wasm):** confirmar que a Camada 1 (`arandu_verify`) cobre o playground in-browser sem exigir solver SMT no navegador.

---

## 9. Possibilidades Futuras (Future Possibilities)

### Fases condicionais de adoção (a ordem executiva fica no roadmap mestre)
- **Fase 0 — Alicerces (sem sintaxe nova):** verificador real de pureza reutilizando `ctfe/vm/admission.rs` e `TrapKind::ContractViolation` nos 4 backends.
- **Fase 1 — Camada 0 + DX + PBT:** sintaxe de contratos, tipos de intervalo, `item_contract_surface` no Salsa, família `V001..V008`, modos `enforce`/`observe`/`ignore`, hover/docs no LSP e `arandu test --pbt`.
- **Fase 2 — Camada 1 (`arandu_verify` puro):** propagação de `requires`/`ensures` para `ValueRangeInfo`, Difference Logic (ABCD) e nível Silver (`@Verify(Silver)` / `@NoPanic`), validados por *Soundness Oracle* e `OptFuzz`.
- **Fase 3 — Camada 2 (`arandu_smt_driver` + `ARANCAS` + `semver-check`):** tradução `AMIR → SMT-LIB2` canônica (`QF_BV`/`QF_LIA`), integração Z3/cvc5 sob `rlimit`, cache `ARANCAS` por VC, `JobKey::Verification` no LSP e `arandu semver-check`.
- **Fase 4 — Extensões avançadas:** recursos abaixo.

### Extensões naturais sobre esta base
- **Recursos estritamente lineares (`@Linear` / *must-move*) sobre OSSA:** impede descartar silenciosamente valores que exigem consumo explícito (ex.: `file.close()` com `Result`, `tx.commit()`/`rollback()`).
- **Limites estáticos de recursos (`@NoAlloc`, `@NoPanic`, `@MaxStack(N)`):** integrados a `EffectFlags` (RFC 0035) e ao grafo de chamadas pós-codegen, sem depender de hacks de linker.
- **Prevenção de deadlocks por *Lock Ordering*:** hierarquia acíclica de locks acoplada à RFC 0039 (`ParkingLot`) e à RFC 0035, usando `requires a.id < b.id` para ordenação dinâmica.
- **Terminação (`@Total`, `decreases`) e *Proof Holes* (`prove _`):** viabiliza laços limitados para eBPF (RFC 0028) e estende a RFC 0036 (*Typed Holes*) para fluxos assistidos por humanos e agentes de IA (estilo *AutoVerus*/*Laurel*).
- **Tempo constante (`secret<T>`) e *Taint Tracking*:** contratos governando `declassify` e sanitização.
- **Translation Validation da AMIR e certificados Alethe:** reutilizar a tradução `AMIR → SMT` no CI do compilador (estilo Alive2/VeriISLE) e exportar certificados verificáveis (*proof-carrying artifacts*) armazenados no CAS (RFC 0019).
