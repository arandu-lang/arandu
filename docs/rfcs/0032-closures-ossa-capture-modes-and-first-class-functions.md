# RFC 0032: Closures, Modos de Captura sob OSSA e Funções de Primeira Classe (`LAMBDA`)

- **Número da RFC:** 0032
- **Título:** Closures, Modos de Captura sob OSSA e Funções de Primeira Classe (`LAMBDA`)
- **Autor(es):** Bruno e Equipe do Compilador Arandu
- **Data de Início:** 2026-10-15
- **Status:** `Implemented` (L1–L3 na 0.3.0; §1–§9 abaixo são o desenho original)
- **Área Principal:** `Frontend` / `Middle-end` / `OSSA` / `Backend`
- **Documentos Relacionados:**
  - [Roadmap mestre](../arandu-compiler-roadmap-v0.1.md)
  - [Modelo semântico de memória](../arandu-semantic-memory-model-v0.1.md)
  - [GenRef R0](0001-generational-fallback-genref.md)
  - [Paralelismo estruturado](0003-structured-parallelism.md)
  - [Proposta de memória semântica](0007-semantic-memory-model.md)
  - [Polimorfismo e witness tables propostos](0034-adaptive-hybrid-polymorphism-and-witness-tables.md)
  - [Efeitos e capacidades propostos](0035-effect-system-polymorphism-and-capability-authority.md)

> **Estado auditado em 2026-10-21:** proposta para avaliação no horizonte 0.3.x,
> com contrato próprio e aceitação ainda pendente. Não bloqueia a 0.2.
> O parser representa lambdas e o staging preserva seleção/escopo. A tipagem
> geral de closures produz U001 e o lowering AMIR mantém essa barreira.
> A exceção já baixada é `std.thread.spawn(move || ...)`, sem parâmetros e com
> capturas próprias Send: vira uma struct de captura e `run()`, não uma closure
> de primeira classe. Chamadas indiretas gerais na linguagem produzem T033.
> Tipos de função, `FunctionRef` e callbacks internos existentes não habilitam
> automaticamente closures executáveis ou funções de primeira classe de uso geral.
>
> **Estado auditado em 2026-12-01:** a 0.3.0 entregou esta RFC
> ([roadmap 0.3.x](../arandu-compiler-roadmap-v0.1.md#03x--instâncias-closures-e-staging-delimitado), trilha LAMBDA) em três recortes: L1 callbacks não
> escapantes por desfuncionalização, sem chamada indireta; L2 valor função
> `{code, env}` e chamada indireta nos quatro backends; L3 closures
> escapantes e com dono. Antes da L2 é preciso decidir a gramática (§8), se a
> chamada indireta é statement ou terminador (§5.2) e o layout do valor função
> (§5.1). O status continua `Draft` até essas decisões.
>
> **Decisões do mantenedor em 2026-11-07** (fecham as questões acima; o
> status continua `Draft` até a L3):
>
> - **Tipo de função (atualizado em 0.3.1):**
>   - `(A, B) -> R`: callback emprestado e não escapante em posição de parâmetro (L1; monomorfizado como `mut ref F`, sem prefixo, com modos nos parâmetros `(ref T, mut ref T) -> R`); não há palavra `fn`.
>   - `func(A, B) -> R`: ponteiro de função puro e não-capturante (C ABI / tabela de callbacks, pode ser armazenado e retornado sem `T100` e rejeita lambdas com captura). Substitui o antigo uso ambíguo de `func(A) R` como mero alias.
>   - `own [once] (A) -> R [+ Send]`: closure com dono e escapante (L3). Suporta múltiplos bounds sintáticos (`+ Send + Sync`), rejeitando `+ Sync` explicitamente porque chamadas através da closure exigem acesso exclusivo.
> - **Literal:** `(x: T) => expr` e `(x) => { ... }` são canônicos, com
>   dois-pontos como em toda declaração; `(x T)` continua aceito. `|x| expr`
>   continua aceito e o formatter normaliza para a seta. `own () => ...` força
>   todas as capturas por movimento; `move` é alias de `own`.
> - **Bloco final** (2026-11-11): `f(a) { corpo }` é `f(a, () => { corpo })` e
>   `f { corpo }` é `f(() => { corpo })`, como no Kotlin e no Swift. O parser
>   baixa o bloco para uma lambda sem parâmetros no último argumento, então
>   typeck e lowering não têm caminho próprio; o T012 de uma função sem esse
>   parâmetro explica o bloco. Na condição de `if`/`while`/`match` o `{` é da
>   instrução.
> - **Capturas:** deduzidas por caminho de projeção: leitura de tipo `Copy`
>   copia, leitura de outro tipo empresta, mutação empresta mutável, consumo
>   move; `own` força movimento. O OSSA as verifica como campos de struct.
> - **Chamada indireta:** statement, o `AmirStmt::Call` com callee operando;
>   os modos dos argumentos vêm do tipo `Func`.
> - **Valor função** (revisto em 2026-11-10): `(A) -> R` é um ponteiro de
>   código fino, de uma palavra, como `fn` no Rust e o ponteiro de função do C
>   e do Zig. Assim, ele cruza a fronteira C sem conversão, como o c2arandu
>   precisa ao traduzir ponteiros de função para `func(...)`. O par
>   `{code, env}` fica para `own (A) -> R` (L3), cujo ambiente no heap começa
>   por `{drop, size, align}`. C: typedef de ponteiro de função; Wasm: índice
>   na tabela de funções; LLVM: `ptr`.
>
> **Estado em 2026-11-10 (L2):** chamada indireta nos quatro backends
> (`call_indirect` no Cranelift e no Wasm, sobre uma tabela `funcref` com
> cada função no próprio índice; chamada por ponteiro no LLVM e no C). São
> valores função:
> - funções livres e associadas;
> - instâncias de funções genéricas fixadas pelo tipo esperado;
> - lambdas sem captura, que viram funções próprias.
>
> Um valor passado a um parâmetro de callback é o próprio callback: o callee
> é instanciado com `F = (A) -> R`, como um `fn` do Rust implementa `FnMut`.
> Restrições:
> - `@Unsafe` e `extern` não viram valor (O013);
> - `@Export` com parâmetros ou retorno agregados (structs, tuplas, `str`,
>   fatias) ainda não vira valor (U001). Com escalares e ponteiros finos, a
>   entrada C é também a interna, então vira valor (2026-11-20), como pede
>   uma tabela de callbacks C como o `lua_CFunction` do Lua; lambdas com
>   captura ainda não viram;
> - a chamada indireta observa todos os efeitos e não é admitida em CTFE.
>
> O T033 foi retirado. Corpus: `tests/corpus/function_values.aru`.
>
> **Estado em 2026-11-10 (L3, encerra a RFC):** `own (A) -> R` é uma closure
> com dono e escapante; `own (A) -> R + Send` pode cruzar threads.
>
> - **Representação:** os lang items `Closure<F>` e `SendClosure<F>` de
>   `std.alloc.closure`, três palavras: código, ambiente e drop do ambiente.
>   `F` é a assinatura do código, `(ptr[u8], A) -> R`, então chamar é a
>   chamada indireta da L2 (`c.code(c.env, args)`). O drop fica na struct, não
>   num cabeçalho do ambiente, como a decisão de 2026-11-07 previa: não
>   depende da ordem dos campos nem lê o heap para destruir.
> - **Módulo ambiente:** `std.alloc.closure` é ligado a todo módulo fora da
>   stdlib como os módulos ambientes de primitivos, sem nome no escopo; o
>   compilador acha os tipos pelo lang item. `Send` sem qualificação, não
>   sombreado, dispensa import na posição de bound.
> - **Criação:** a lambda (com ou sem `own`) onde o tipo esperado é `own`
>   vira recipe + função de código sintetizada; as capturas movem ou copiam
>   para `Closure.make<Env, F>`, que aloca. Sem captura, ou de uma função
>   nomeada, `Closure.fromFunction<F>` não aloca. Um valor `(A) -> R` local
>   copia o ponteiro para o ambiente.
> - **Chamada:** o dono ou um `mut ref` chamam; `ref` compartilhado não
>   (T026), o que exclui duas chamadas mudando as capturas ao mesmo tempo.
>   Um temporário é avaliado uma vez num local sintético que vive até o fim
>   da chamada (`TypeInfo::closure_temporaries`, bloco `Scope` no HIR), e os
>   argumentos antes dele mantêm a ordem do fonte. Efeitos: `ANY_CALL`.
> - **Capturas:** nenhuma referência ou view (`ref`, `[]T`, `str`) — O010,
>   fail-closed como o modelo de memória exige; `+ Send` prova cada captura
>   (T025). `SendClosure` é `Send` e nunca `Sync`/`Copy`; `Closure` não é
>   nenhum.
> - **Ajustes do typeck** (como os do rustc): `+ Send` vira `own` sem `Send`
>   onde esperado (`SendClosure.local`), e `thread.spawn(c)` roda uma closure
>   `Send` sem parâmetros como `ClosureJob<R>`. Um local `own` é emprestado a
>   um parâmetro de callback por um adaptador que o toma por `mut` borrow.
> - **Recusas:** assinatura `extern` (T049); `@Export` pela regra de ABI C;
>   closure com captura em bare-metal (T099), enquanto a sem captura segue
>   disponível; CTFE pela chamada indireta.
> - **Capturas genéricas:** ambiente, método e código herdam os parâmetros de
>   tipo do item pai quando uma captura ou a assinatura os menciona; cada
>   instância do item os instancia. Fecha o U001 que a L1 deixou.
>
> - **`own once (A) -> R [+ Send]`** (o `FnOnce` do Rust): lang items
>   `OnceClosure<F>`/`SendOnceClosure<F>`, quatro palavras (código, ambiente,
>   `drop` se nunca chamada, `finish` depois da chamada). O método recebe
>   `own Env` e o código começa com `OnceClosure.take<Env>(env)`, então o
>   corpo consome as capturas. A chamada é
>   `{ let call = release(c); call.code(call.env, args) }`; destruir o
>   `OnceCall` roda o `finish`. Só o dono chama (por referência é T026) e o
>   move checker recusa a segunda chamada. Toda closure vira `once` onde é
>   esperada (`Closure.once`, `SendClosure.once`/`localOnce`), nunca o
>   inverso; `thread.spawn` roda jobs `once`.
> - **Soundness do consumo:** consumir uma captura numa closure que pode
>   rodar de novo é O016. A L3 fechou o buraco que deixava `return p.campo`,
>   o valor de um bloco ou o corpo de uma closure mover para fora de uma
>   referência sem diagnóstico, e o falso positivo de `let owned = name`
>   seguido de um `if`. Valores de função `(A) -> R` são `Copy`.
>
> Corpus `own_closures.aru`, `once_closures.aru`, `generic_closures.aru`
> (todos os backends, Wasmtime incluído, IR LLVM compilado) e
> `own_closures_threads.aru` (backends nativos); testes em
> `query_suite/owning_closures.rs` e `cli_ownership_regressions.rs`.
>
> Pontos de melhoria: os diagnósticos de IDE por função
> (`file_ide_diagnostics`) não analisam os métodos sintetizados de closures,
> então o O016 de uma captura consumida aparece na build e não no editor.

---

## 1. Resumo

Esta RFC propõe closures com capturas verificadas pelo OSSA e valores chamáveis
com ambiente explícito, preservando as fronteiras parser → resolve → typeck →
AMIR → backend. Sintaxe, classificação de chamadas e ABI abaixo são desenho
proposto, não APIs liberadas pela implementação atual.

Os objetivos são:

1. Parâmetros de callback não escapantes com escrita simples, proposta como
   `f: fn(A): B`, sem exigir anotação de armazenamento em cada chamada.
2. Capturas por caminho de projeção, distinguindo `Copy`, `Borrow`, `BorrowMut`
   e `Move`, sem enfraquecer as regras existentes de aliases e destruição.
3. Ambientes proprietários explícitos, com a grafia proposta `own fn(A): B`,
   para usos que sobrevivam à chamada original quando seus recursos permitirem.
4. Conversão de closures em ambiente e thunk tipados, com paridade demonstrada
   em C, Cranelift e Wasm antes de habilitar a superfície correspondente.

A referência de projeto inclui parâmetros não escapantes de Swift, captura
por projeção da Rust RFC 2229 e rastreamento de capturas/capacidades de Scala 3
Capture Checking e Effekt. Essas inspirações não provam a segurança ou os custos
da proposta Arandu.

## 2. Motivação

Callbacks que acessam estado local precisam preservar seu lifetime; ambientes
proprietários precisam destruir suas capturas exatamente uma vez. Um ponteiro
para código não representa sozinho essas duas obrigações. O objetivo é evitar
que a ergonomia esconda captura de recursos, mutabilidade, escape ou alocação.

Uma representação candidata para callbacks emprestados é `(code, env)`.
Quando o ambiente tiver tamanho conhecido e lifetime limitado, ele poderá usar
storage do chamador ou ser eliminado por especialização. Isso não garante
stack em todos os casos nem zero heap: tamanho, alinhamento, recursão, suspensão,
retornos e retenção precisam ser admitidos pelo contrato de armazenamento.
Inlining e desvirtualização são otimizações posteriores, não pressupostos de
correção nem garantias de O1/O2.

## 3. Guia proposto

Os exemplos desta seção ilustram intenção de sintaxe. Não são exemplos que o
compilador atual promete aceitar ou executar.

```arandu
func somar(numeros: []i32): i32 {
    let mut acumulado: i32 = 0
    numeros.forEach(n => { acumulado = acumulado + n })
    return acumulado
}

func criarSomador(base: i32): own fn(i32): i32 {
    return own (x: i32) => x + base
}
```

`fn(A): B` em posição de parâmetro propõe um callback cujo ambiente não pode
ser retido além do lifetime admitido. O callee não poderá retorná-lo, armazená-lo
em um objeto mais duradouro ou encaminhá-lo a outro parâmetro sem contrato
compatível. Suspensão e execução concorrente exigem provas adicionais; a palavra
“não escapante” não concede essas capacidades.

`own fn(A): B` propõe propriedade do ambiente e de suas capturas movidas. Isso
não implica que a closure só possa ser chamada uma vez: mover um `Buffer` para
o ambiente e apenas lê-lo pode permitir várias chamadas; consumi-lo durante a
chamada exige classificação consumível. Retornar uma closure proprietária não
transforma uma referência capturada em referência de lifetime ilimitado.

O prefixo proposto `own` força transferência de valores afins para o ambiente,
sem duplicar owners; campos Copy podem ser copiados conforme a política de
captura aceita. A proposta ainda precisa definir a interação entre essa grafia,
inferência e modificadores explícitos antes de congelar a gramática.

## 4. Contrato de capturas

### 4.1 Modos e comportamento observável

| Modo proposto | Conteúdo do ambiente | Obrigação |
| --- | --- | --- |
| `Copy` | snapshot do valor no momento da criação | tipo Copy e cópia sem duplicação de recurso afim; alterações posteriores do original não alteram o snapshot |
| `Borrow` | referência compartilhada ao lugar capturado | origem viva durante todos os usos; nenhuma mutação conflitante |
| `BorrowMut` | referência exclusiva ao lugar capturado | exclusividade pelo intervalo de liveness do ambiente e de seus usos derivados |
| `Move` | valor transferido para o ambiente | origem movida, drops elaborados uma vez e armazenamento que sobreviva a todos os usos |

Capturar um valor Copy por snapshot ou por empréstimo pode mudar o resultado
observável. A inferência não poderá trocar os dois apenas por custo de cópia.
A política padrão e as formas explícitas para escolher entre eles precisam de
aceitação e fixtures próprias.

Para cada uso externo, a análise deverá distinguir leitura, mutação, empréstimo
e consumo. Caminhos sobrepostos colapsam para um ancestral que preserve todas
as obrigações; não existe uma ordem linear de modos que resolva todo conflito
entre mover e emprestar. Campos comprovadamente disjuntos podem permanecer
separados. Índices dinâmicos, dereferences e aliases sem prova continuam
conservadores. Mover parcialmente um tipo com destrutor explícito permanece
sujeito à restrição existente de exigir o valor íntegro no destrutor.

### 4.2 Captura e capacidade de chamada

A propriedade do ambiente é distinta do modo de chamar:

- Leitura requer acesso compartilhado ao ambiente quando todos os usos permitirem.
- Mutação requer acesso exclusivo e impede chamadas concorrentes conflitantes.
- Consumo de captura não-Copy exige transferência na chamada; uma segunda
  chamada deve ser rejeitada, inclusive após joins e chamadas indiretas.

Cada função de ordem superior deverá declarar um contrato verificável para o
callback. A assinatura não pode prometer chamadas repetidas e depois aceitar
um ambiente consumível. Compartilhar ou transferir entre threads exige contrato
de recursos/capacidades; GenRef R0 é thread-confined e não resolve esse requisito.

## 5. Ambiente, storage e lowering propostos

### 5.1 Ambiente e lifetime

Cada lambda teria uma descrição de ambiente tipada e um thunk independente,
com assinatura conceitual `(env, args...) -> result`. A ordem de capturas deve
ser canônica; informações de origem e projeções precisam sobreviver até os
passes que verificam ownership e elaboram destruição.

Um ambiente local não escapante pode usar um local AMIR com `StorageLive`,
`StorageDead`, definite-init e drops. Resultados que apontem para capturas
precisam de contrato de retorno emprestado compatível com o lifetime do ambiente.
Uma referência derivada que continue viva também prolonga o empréstimo; “última
chamada da closure” isoladamente não determina quando liberar o ambiente.

Ambientes proprietários retornados podem precisar de transporte por valor,
destino fornecido pelo chamador ou container com allocator explícito. A escolha
ainda exige layout/ABI e prova de escape. Um par de duas palavras não contém
por si só tamanho, alinhamento e destrutor de qualquer ambiente apagado; essas
obrigações precisam de especialização ou metadata definida. Não há um limite
SOO de 24 bytes aceito por esta RFC.

Referências capturadas só podem escapar se suas origens sobrevivem ao destino,
com prova no contrato público. Não se converte automaticamente um empréstimo
inválido em GenRef. Uso explícito de handles existentes mantém o contrato R0 e
não permite devolver um ponteiro para frame ou shadow stack já encerrado.

### 5.2 Chamada e representação por backend

Uma operação de chamada indireta tipada é proposta, mas sua forma exata como
statement ou terminador ainda precisa de decisão de IR. A representação atual
usa `AmirStmt::Call`; esta RFC não declara uma variante `CallIndirect` existente.
Qualquer extensão precisa atualizar os visitors canônicos, validação SSA/OSSA,
liveness, DCE, efeitos, reachability, hashes, remapeamento, drop glue e backends.

| Backend | Caminho candidato | Prova exigida |
| --- | --- | --- |
| Cranelift | `call_indirect` com contexto oculto e assinatura de alvo | calling convention, argumentos/retornos agregados, ownership do ambiente e adapters host |
| C | struct de callback tipada com função e contexto | protótipo compatível, layout/alinhamento, aliasing e lifetime de contexto; sem converter todo tipo de ponteiro indiscriminadamente |
| Wasm | índice em tabela e `call_indirect` com tipo validado | assinatura/tabela, bounds, memória linear do ambiente e transferência antes de restaurar shadow stack |

O índice da tabela Wasm não é um ponteiro nativo. A forma `(code, env)` e suas
larguras são dependentes do alvo; não se promete um layout universal de duas
palavras para todo chamável proprietário. Funções sem captura podem usar um
adapter com contexto vazio, mas coerção e invocação públicas continuam pendentes.
A existência de chamadas/callbacks internos não demonstra essa superfície.

## 6. Incrementalidade, diagnóstico e gates

A origem de cada ambiente/thunk deve ser determinística e ligada ao owner,
preservando `SymbolId { file_id, local_id }`. Índices locais de lambdas precisam
de invalidação correta quando a estrutura do corpo muda; offsets ou contadores
globais dependentes de threads não são identidade suficiente de cache.

Edições de corpo sem mudança de superfície podem preservar `exported_symbols`.
Alterar tipo inferido, efeito ou contrato público de retorno/captura pode exigir
invalidação. Isso precisa de regressões clean/incremental, não de uma promessa
de que editar qualquer lambda nunca afetará importadores.

A habilitação de um recorte requer casos aceitos e rejeitados de captura Copy,
move, borrow compartilhado/exclusivo, projeções sobrepostas/disjuntas, retorno
emprestado, escape, drop sem chamada e após chamada consumível, branches, loops,
recursão e cancelamento de análise. A integração deve demonstrar paridade nos
backends admitidos e acompanhar clientes IDE. Novos diagnósticos precisam de
`DiagCode`, catálogo e docs; O010/O004 não são códigos reservados por esta RFC.

A fila e a decisão de versão pertencem somente ao roadmap. Runtime de closures
e admissão de chamadas indiretas em CTFE são contratos distintos: estabilizar
um deles não habilita o outro. A VM exigiria ambientes puros, identidades
congeladas e contabilidade compartilhada de fuel/frames/valores, sem ponteiros
do runtime ou do host.

## 7. Alternativas e arte prévia

Alocar todos os ambientes em heap, especializar todo callback ou usar um
callback apagado são alternativas com custos distintos. A proposta prefere
admitir caminhos delimitados e medir compile-time, tamanho e runtime antes de
escolher mecanismos globais. Nenhuma alternativa foi implementada ou rejeitada
formalmente apenas pela inclusão desta RFC.

As referências de desenho permanecem Swift (parâmetros não escapantes), Rust
RFC 2229 (capturas disjuntas), Scala 3 Capture Checking e Effekt (capturas e
capacidades). Comparações quantitativas ou alegações sobre outros compiladores
precisam de fontes e workloads próprios; não são gates de correção do Arandu.

## 8. Questões em aberto e possibilidades

- Gramática final de parâmetros não escapantes, ambientes proprietários e modos
  explícitos de captura, com política observável para snapshots Copy.
- Como expressar leitura, mutação e consumo no contrato de chamada sem esconder
  restrições exigidas pelo corpo da função de ordem superior.
- Representação de ambientes apagados, metadata de destruição, limites de
  storage e contratos de suspensão/threads/FFI.
- Recorte inicial de runtime e eventual admissão separada em CTFE.
- Especialização e desvirtualização com alvo comprovadamente conhecido: precisam
  de benchmark e preservação de efeitos/retornos. Uma chamada não equivale a um
  `Goto` simples; argumentos, continuação e ABI devem permanecer corretos.
