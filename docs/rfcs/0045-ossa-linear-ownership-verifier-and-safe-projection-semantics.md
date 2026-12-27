# RFC 0045: Verificação Linear de Ownership na AMIR e Semântica de Projeções Seguras

- **Número da RFC:** 0045
- **Título:** Verificação Linear de Ownership na AMIR (OSSA) e Semântica de Projeções Seguras (`?.` / `?[]`)
- **Autor(es):** Arandu Language Contributors
- **Data de Início:** 2026-12-25
- **Status:** `Implemented` (Fases 1, 2 e 3 concluídas)
- **Área Principal:** `Middle-end`
- **PR da RFC:** Em acompanhamento nesta série de PRs
- **Issue de Acompanhamento:** Relacionada às RFCs 0007, 0022, 0032, 0033 e 0043

---

## Fronteira de implementação e evidência

- **Data de referência:** 2026-12-25 (pós-`v0.4.1`).
- **Partes entregues (Fases 1, 2 e 3):**
  - Semântica canônica de `?.` e `?[]` para payloads não-`Copy` em `arandu_semantics::passes::lower_amir::expr::control`: projeção de *place* com `Move` para campos owned (`Option<Holder>?.s`), `O002` para campos não-`Copy` atrás de referência (`Option<ref Holder>?.s`), `O015` para indexação segura de elementos não-`Copy` (`Option<Vec<String>>?[0]`), e projeção in-place `Variant`/`Payload`/`Field(data)`/`Index` em `lower_safe_index` para `Option<Vec<T>>?[i]` e `Vec<T>?[i]` (corrigindo cópia rasa `OSSA-COPY` encontrada pelo fuzzer).
  - Verificadores estruturais na AMIR (`crates/arandu_middle/src/amir_validate.rs` e `crates/arandu_mir/src/verify.rs`):
    - `OSSA-COPY` (Leis 1 e 2): impede extração não-`Copy` via `IndexAccess` ou `FieldAccess` sobre base `Copy` sem transferência de ownership.
    - `OSSA-MEM`, `OSSA-EQ` e `OSSA-DEF`: exige `is_memory=true` e inicialização antes de `Deref`, proíbe igualdade escalar bruta em agregados e exige definição para todo temp lido em bloco alcançável.
    - `OSSA-LINEAR` inter-blocos (Lei 3): análise forward *MAY-moved* sobre a CFG alcançável (com redefinição de `lhs` e `block_params` matando o estado), impedindo `Move` duplo de temps lineares intra-bloco, entre blocos e através de backedges de laço.
    - `OSSA-CONSERVE` pós-drop (`verify_no_double_destroy` em `crates/arandu_mir/src/verify.rs`, executado em debug ao final de `optimize_amir_checked_with_context`): análise forward *MUST-destroyed* por interseção entre predecessores alcançáveis garantindo ausência de `Destroy` duplo incondicional em locais raiz.
  - Gerador e oráculo diferencial não-`Copy` no `AranduSmith` (`crates/arandu_fuzz_support/src/smith/noncopy.rs`, conectado em `smith/oracle.rs` com amostragem determinística em `seed % 16 == 3`): gera grafos com `String`, `Vec<int>`, `Holder` e `Tracked` (`@Destructor`) combinando `?.`, `?[]`, `?`, `??`, `if let`, `match`, move condicional com *drop flags* e laços com `break`/`continue`, verificando `CREATED == DROPPED` e paridade entre Cranelift (`O0`/`O1`/`O2`/`Os`), C, Wasm e LLVM.
  - Correção no backend LLVM (`crates/arandu_backend_llvm/src/codegen/func_emit.rs`): garante stack slot para `TempId(0)` sempre que `temp_zero_needs_slot(func)` for verdadeiro mesmo com `counts[0] == 1` (descoberta pelo oráculo não-`Copy` em `O2`).
  - Testes: `arandu_semantics/tests/amir.rs`, `arandu_mir/src/verify.rs`, `arandu_cli/tests/index_trait.rs` e `arandu_fuzz_support/src/smith/tests.rs` (`synthesized_noncopy_ownership_graphs_preserve_exact_once_drops_across_backends` com 24 seeds em Cranelift×C×Wasm e `synthesized_noncopy_ownership_matches_llvm_backend` com 6 seeds em LLVM).

---

## 1. Resumo (Summary)

Esta RFC fecha uma classe inteira de bugs de segurança de memória (`I-unsound`) em compiladores com ownership afim: casos em que código 100% seguro (fora de `unsafe`) passa pelo typechecker e borrow checker, mas um operador no lowering HIR→AMIR ou um passe de otimização duplica silenciosamente um valor não-`Copy` via `AmirOperand::Copy`, gerando `double free` ou `use-after-free` em runtime.

A proposta une o rigor do **OSSA Ownership Verifier do Swift SIL** com a modelagem por *place* e *drop flags* zero-cost do **Rust MIR**, definindo:
1. **Quatro leis estruturais invioláveis** para a AMIR (verificadas mecanicamente pelo compilador, falhando com `ICE` nos testes/fuzzing antes que qualquer `double free` chegue ao usuário).
2. **Semântica explícita e segura para projeções opcionais (`?.` e `?[]`)** com payloads `Copy` e não-`Copy`.

---

## 2. Motivação (Motivation)

Em compiladores escritos em linguagens seguras (como Rust), a segurança de memória do **compilador** não implica automaticamente a segurança de memória do **código gerado**. Quando um novo operador de controle (`?`, `?.`, `?[]`, `??`, `catch`, `match`, `if let`) é baixado para AMIR:
- Se o lowering emitir `AmirRvalue::FieldAccess` ou `AmirRvalue::IndexAccess` sobre um operando `Copy` para um campo/elemento `String` ou `Vec<T>`, o `move_checker` não vê transferência de ownership do *place* de origem.
- O `drop_elaborate` mantém o valor original como `Available` e emite `destroy` para ele **e** para o valor extraído, causando `free(): double free detected` em código puramente seguro.
- Em `v0.4.1`, esse padrão ocorreu exatamente em `lower_safe_field` (`?.`) e `lower_safe_index` (`?[]`) em `arandu_semantics`.

Sem uma invariante estrutural na AMIR, cada operador futuro ou refatoração de passe de otimização pode reintroduzir bugs `I-unsound` silenciosos.

---

## 3. Explicação em Nível de Guia (Guide-Level Explanation)

### Semântica de `?.` (acesso seguro a campo)

1. **Campo `Copy` (números, `bool`, `str`, structs `Copy`):** leitura pura; o `Option` original continua disponível após a expressão.
2. **Campo não-`Copy` em `Option<T>` owned (`String`, `Vec<T>`, structs com recursos):**
   ```arandu
   struct Holder { s: String, other: String }

   func takeName(opt: Holder?): String? {
       return opt?.s // move parcial de opt::Some.s; `other` é destruído normalmente
   }
   ```
   - No caminho `Some`, `opt?.s` **move** apenas o campo `s` para o `Option<String>` retornado; os demais campos de `Holder` (`other`) têm seu destrutor executado normalmente e `s` **não** é destruído duas vezes.
   - Reusar `opt` após mover um campo não-`Copy` emite `O001` (use-after-move) em tempo de compilação.
3. **Campo não-`Copy` atrás de referência (`Option<ref Holder>` ou `Option<mut ref Holder>`):**
   - Rejeitado em tempo de compilação com `O002` (`cannot move a non-Copy field out through a borrowed place`), orientando o usuário a usar `.clone()` ou `if let`.

### Semântica de `?[]` (indexação segura)

1. **Elemento `Copy` (`Option<Vec<int>>`, `Option<[4]f32>`):** leitura segura retornando `Option<Elem>`.
2. **Elemento não-`Copy` (`Option<Vec<String>>`):**
   - Mover um elemento não-`Copy` por índice deixaria um espaço não-inicializado no contêiner.
   - Rejeitado em tempo de compilação com `O015` (consistente com `v[i]` direto), orientando o usuário a usar `if let` + `get(i)` / `ref` ou `.clone()`.

---

## 4. Explicação em Nível de Referência (Reference-Level Explanation)

### 4.1 As Quatro Leis de Ownership na AMIR

1. **Lei 1 — `Copy` Estrito para Não-`Copy`:**
   `AmirOperand::Copy(t)` sobre um valor de tipo não-`Copy` só é permitido em operações estritamente *read-only* que não criam um segundo dono do valor (`Discriminant`, `Len`, `Borrow`, `BorrowMut`, `EnumPayload` com proveniência rastreada, comparações por referência).
2. **Lei 2 — Extração de Sub-valor Não-`Copy` Exige *Place* e `Move`:**
   `AmirRvalue::FieldAccess` e `AmirRvalue::IndexAccess` **nunca** podem produzir um `lhs` de tipo não-`Copy` (com drop) a partir de um operando `AmirOperand::Copy`. Extrações de campos não-`Copy` devem usar `AmirRvalue::Load(place)` (com projeções explícitas `Variant`/`Payload`/`Field`) seguido de `AmirOperand::Move`, para que `move_checker::walk::compute_temp_origins` preserve a proveniência exata do *place*.
3. **Lei 3 — Conservação 1-para-1 de Ownership (Fase 3, estilo Swift OSSA):**
   Ao longo de todo caminho viável na CFG até `Return`/`Unreachable`, cada *place* não-`Copy` inicializado deve sofrer exatamente uma transição terminal (`Move` definitivo ou `Destroy` estático/guardado por *drop flag* mutuamente exclusiva).
4. **Lei 4 — Invariância Pós-Otimização:**
   Passes AMIR (DCE, SROA, inlining, jump threading, simplificação de CFG) preservam as Leis 1–3; violações em testes/fuzzing falham com `Diagnostic::ice(ICE-GEN-002, ...)`.

### 4.2 Lowering Canônico de `?.` e `?[]`

- **`lower_safe_field` (`crates/arandu_semantics/src/passes/lower_amir/expr/control.rs`):**
  - Se `is_copy(field_ty)`: mantém leitura não-destrutiva.
  - Se `!is_copy(field_ty)` e payload passa por `Ref`/`RefMut`/`Ptr`: emite `O002MoveWhileBorrowed`.
  - Se `!is_copy(field_ty)` e payload é owned: garante um *place* de origem (`scrutinee_source_place(base_op)` ou materialização em local do compilador para rvalues temporários), projeta `place::Variant(OPTION_SOME_TAG)::Payload(0).Field(field_sym)`, emite `Load(place)` e constrói o resultado com `AmirOperand::Move(field_val_tmp)`.
- **`lower_safe_index` (`crates/arandu_semantics/src/passes/lower_amir/expr/control.rs`):**
  - Se `!is_copy(elem_ty)`: emite `O015MoveOutOfIndex`.

---

## 5. Invariantes de Arquitetura e Desvantagens (Drawbacks & Invariants)

- **Preservação de fronteiras:** as verificações vivem em `arandu_mir` usando exclusivamente `&dyn AmirTypeContext` (sem depender do AST ou `arandu_typeck`), respeitando `check-architecture`.
- **Early-cutoff e determinismo:** o verificador opera por função (`AmirFunc`), sem I/O ou `HashMap` não-determinístico, mantendo a granularidade incremental por item no Salsa/LSP.
- **Custo:** verificação linear $O(|stmts|)$ por função; zero overhead em runtime.

---

## 6. Racional e Alternativas (Rationale & Alternatives)

- **Alternativa rejeitada 1 (rejeitar `?.` para todo campo não-`Copy`):** penalizaria ergonomia de tipos comuns como `cfg?.host` (`String?`). O move parcial por *place* é seguro, zero-cost e consistente com `match` e `opt?`.
- **Alternativa rejeitada 2 (clonar automaticamente em `?.` / `?[]`):** viola o princípio de custo explícito da Arandu (cópias de heap nunca são implícitas).

---

## 7. Arte Prévia (Prior Art)

- **Swift SIL OSSA Verifier:** garante uso consumidor único em SSA após cada passe de otimização, mas é acoplado a ARC (`@owned`/`@guaranteed`).
- **Rust MIR Drop Elaboration & `mir-validator`:** suporta *partial moves* zero-cost na stack com *drop flags*, mas historicamente permitiu bugs `I-unsound` quando lowering emitia `Operand::Copy` indevido.
- **Koka / Lean 4 (Perceus):** linearidade exata com *reuse*, porém dependente de RC em runtime.

A RFC 0045 combina a verificação estrutural de IR do Swift OSSA com a semântica afim zero-cost por *place* do Rust MIR.

---

## 8. Questões em Aberto (Unresolved Questions)

- Na Fase 3, definir se a verificação completa da Lei 3 (conservação 1-para-1 por caminho CFG) roda sempre em `validate_amir` ou atrás de `cfg!(debug_assertions)` / flag de verificação para manter latência mínima em `--release` de projetos muito grandes.
