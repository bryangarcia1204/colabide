;; Extensión de ejemplo de ColabIDE (ABI v1, ver crates/colabide-core/src/ext.rs).
;; Pasa a mayúsculas (ASCII) el texto seleccionado. Escrita en WAT para no depender
;; de ningún toolchain: cualquier lenguaje que compile a wasm32 (Rust, Zig, C, TinyGo,
;; AssemblyScript…) sirve igual si exporta memory, alloc y run.
;; extension.wasm se genera desde aquí con: cargo test --release -p colabide-core ext::
(module
  (import "colabide" "log" (func $log (param i32 i32)))
  (memory (export "memory") 2)
  (global $heap (mut i32) (i32.const 1024))
  (data (i32.const 0) "upper ok")
  (data (i32.const 16) "{\"edits\":[[")
  (func (export "alloc") (param $n i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $heap))
    (global.set $heap (i32.add (global.get $heap) (local.get $n)))
    (local.get $p))
  ;; Busca un número tras la clave "selection":[ … en la entrada y lo devuelve.
  (func $num (param $p i32) (result i32 i32)
    (local $v i32)
    (block $done
      (loop $l
        (br_if $done (i32.lt_u (i32.load8_u (local.get $p)) (i32.const 48)))
        (br_if $done (i32.gt_u (i32.load8_u (local.get $p)) (i32.const 57)))
        (local.set $v (i32.add (i32.mul (local.get $v) (i32.const 10)) (i32.sub (i32.load8_u (local.get $p)) (i32.const 48))))
        (local.set $p (i32.add (local.get $p) (i32.const 1)))
        (br $l)))
    (local.get $v) (local.get $p))
  (func (export "run") (param $in i32) (param $len i32) (result i64)
    (local $p i32) (local $a i32) (local $b i32) (local $t i32) (local $o i32) (local $i i32) (local $c i32)
    (call $log (i32.const 0) (i32.const 8))
    ;; selección: buscar '[' (la primera es la de "selection")
    (local.set $p (local.get $in))
    (block $f (loop $l
      (br_if $f (i32.eq (i32.load8_u (local.get $p)) (i32.const 91)))
      (local.set $p (i32.add (local.get $p) (i32.const 1))) (br $l)))
    (call $num (i32.add (local.get $p) (i32.const 1)))
    (local.set $p) (local.set $a)
    (call $num (i32.add (local.get $p) (i32.const 1)))
    (local.set $p) (local.set $b)
    ;; texto: tal cual tras el byte 0 que cierra el JSON
    (local.set $p (local.get $in))
    (block $f (loop $l
      (br_if $f (i32.eqz (i32.load8_u (local.get $p))))
      (local.set $p (i32.add (local.get $p) (i32.const 1))) (br $l)))
    (local.set $t (i32.add (local.get $p) (i32.const 1)))
    ;; salida
    (local.set $o (global.get $heap))
    (local.set $p (local.get $o))
    (memory.copy (local.get $p) (i32.const 16) (i32.const 11)) ;; {"edits":[[
    (local.set $p (i32.add (local.get $p) (i32.const 11)))
    (local.set $p (call $itoa (local.get $p) (local.get $a)))
    (i32.store8 (local.get $p) (i32.const 44))
    (local.set $p (call $itoa (i32.add (local.get $p) (i32.const 1)) (local.get $b)))
    (i32.store16 (local.get $p) (i32.const 0x222c)) ;; ,"
    (local.set $p (i32.add (local.get $p) (i32.const 2)))
    (local.set $i (local.get $a))
    (block $f (loop $l
      (br_if $f (i32.ge_u (local.get $i) (local.get $b)))
      (local.set $c (i32.load8_u (i32.add (local.get $t) (local.get $i))))
      (if (i32.and (i32.ge_u (local.get $c) (i32.const 97)) (i32.le_u (local.get $c) (i32.const 122)))
        (then (local.set $c (i32.sub (local.get $c) (i32.const 32)))))
      (i32.store8 (local.get $p) (local.get $c))
      (local.set $p (i32.add (local.get $p) (i32.const 1)))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br $l)))
    (i32.store (local.get $p) (i32.const 0x7d5d5d22)) ;; "]]}
    (local.set $p (i32.add (local.get $p) (i32.const 4)))
    (i64.or (i64.shl (i64.extend_i32_u (local.get $o)) (i64.const 32))
            (i64.extend_i32_u (i32.sub (local.get $p) (local.get $o)))))
  ;; escribe n en decimal en p; devuelve el final
  (func $itoa (param $p i32) (param $n i32) (result i32)
    (local $d i32) (local $q i32) (local $e i32)
    (local.set $d (i32.const 1))
    (local.set $q (local.get $n))
    (block $f (loop $l
      (br_if $f (i32.lt_u (local.get $q) (i32.const 10)))
      (local.set $q (i32.div_u (local.get $q) (i32.const 10)))
      (local.set $d (i32.add (local.get $d) (i32.const 1))) (br $l)))
    (local.set $e (i32.add (local.get $p) (local.get $d)))
    (loop $l
      (local.set $d (i32.sub (local.get $d) (i32.const 1)))
      (i32.store8 (i32.add (local.get $p) (local.get $d)) (i32.add (i32.const 48) (i32.rem_u (local.get $n) (i32.const 10))))
      (local.set $n (i32.div_u (local.get $n) (i32.const 10)))
      (br_if $l (i32.gt_u (local.get $d) (i32.const 0))))
    (local.get $e))
)
