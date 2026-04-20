;; Tiny demo module: four functions in a four-slot table. After splitting,
;; `cold_a` and `cold_b` move out of `primary.wasm` and into `secondary.wasm`,
;; while `hot` and `hot2` stay in primary.
(module
  (type $i_i (func (param i32) (result i32)))
  (memory 1)
  (table 4 4 funcref)
  (elem (i32.const 0) $hot $cold_a $cold_b $hot2)

  (func $hot (param i32) (result i32)
    local.get 0
    i32.const 1
    i32.add)

  (func $cold_a (param i32) (result i32)
    local.get 0
    i32.const 100
    i32.mul)

  (func $cold_b (param i32) (result i32)
    local.get 0
    i32.const 7
    i32.add)

  (func $hot2 (param i32) (result i32)
    local.get 0
    i32.const 2
    i32.shl)

  (func (export "call_hot")    (param i32) (result i32) local.get 0 call $hot)
  (func (export "call_cold_a") (param i32) (result i32) local.get 0 call $cold_a)
  (func (export "call_cold_b") (param i32) (result i32) local.get 0 call $cold_b)

  (func (export "dispatch") (param i32 i32) (result i32)
    local.get 1
    local.get 0
    call_indirect (type $i_i)))
