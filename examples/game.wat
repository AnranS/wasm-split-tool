;; game.wat — a richer demo module for examples/.
;;
;; Goals:
;;   - 4 distinct cold type signatures  -> archive mode builds 4 dedup'd
;;     trampoline WebAssembly.Instances (one per type)
;;   - 9 cold functions                 -> `--batch-size 3` splits the body
;;     archive into 3 batches (vs 1 batch at the default of 32)
;;   - cold -> hot direct call           (open_inventory -> rand)
;;   - cold -> cold direct call          (boss_battle_init -> open_inventory,
;;                                        achievement_unlock -> save_game)
;;   - shared mutable globals            (frame_count, rand_state)
;;   - shared linear memory + data seg   (save slots at offset 1024)
;;   - deterministic exports so a Node harness can assert every return value
;;
;; Table layout is chosen so `tableIdx == funcidx` for every non-export
;; function, which keeps the archive manifest easy to reason about:
;;
;;     funcidx / tableIdx
;;       0  $frame_step            hot   (i32)     -> i32
;;       1  $entity_update         hot   (i32,i32) -> ()
;;       2  $rand                  hot   ()        -> i32
;;       3  $open_inventory        cold  (i32)     -> i32
;;       4  $boss_battle_init      cold  (i32)     -> i32
;;       5  $save_game             cold  (i32)     -> ()
;;       6  $load_game             cold  (i32)     -> i32
;;       7  $settings_apply        cold  (i32,i32) -> i32
;;       8  $achievement_unlock    cold  (i32,i32) -> i32
;;       9  $credits_show          cold  ()        -> i32
;;      10  $credits_version       cold  ()        -> i32
;;      11  $debug_dump            cold  (i32)     -> ()
;;
;; Cold type signatures in play:
;;   (i32)     -> i32     -> open_inventory, boss_battle_init, load_game
;;   (i32,i32) -> i32     -> settings_apply, achievement_unlock
;;   ()        -> i32     -> credits_show, credits_version
;;   (i32)     -> ()      -> save_game, debug_dump
;; => 4 distinct types, archive mode creates exactly 4 trampoline modules.

(module
  (type $i_i   (func (param i32)     (result i32)))
  (type $ii_i  (func (param i32 i32) (result i32)))
  (type $v_i   (func                 (result i32)))
  (type $i_v   (func (param i32)))
  (type $ii_v  (func (param i32 i32)))

  (memory (export "memory") 1)

  ;; Mutable globals simulate an Emscripten/Unity runtime's __stack_pointer:
  ;; primary exports them, secondary imports them (archive_builder.rs).
  (global $frame_count (mut i32) (i32.const 0))
  (global $rand_state  (mut i32) (i32.const 1))

  ;; Persistent save slots live at memory offset 1024..1040.
  (data (i32.const 1024)
    "\00\00\00\00"
    "\00\00\00\00"
    "\00\00\00\00"
    "\00\00\00\00")

  (table 12 12 funcref)
  (elem (i32.const 0)
    $frame_step $entity_update $rand
    $open_inventory $boss_battle_init
    $save_game $load_game
    $settings_apply $achievement_unlock
    $credits_show $credits_version
    $debug_dump)

  ;; ── hot (stays in primary) ──────────────────────────────────────────

  (func $frame_step (type $i_i)
    global.get $frame_count
    local.get 0
    i32.add
    global.set $frame_count
    global.get $frame_count)

  (func $entity_update (type $ii_v)
    (local $addr i32)
    local.get 0
    i32.const 4
    i32.mul
    local.set $addr
    local.get $addr
    local.get $addr
    i32.load
    local.get 1
    i32.add
    i32.store)

  ;; LCG: state = state * 1103515245 + 12345 (mod 2^32), return new state.
  (func $rand (type $v_i)
    global.get $rand_state
    i32.const 1103515245
    i32.mul
    i32.const 12345
    i32.add
    global.set $rand_state
    global.get $rand_state)

  ;; ── cold (moves to secondary / archive) ─────────────────────────────

  ;; cold → hot direct call: $rand must be rewritten to call_indirect.
  (func $open_inventory (type $i_i)
    local.get 0
    i32.const 10
    i32.mul
    call $rand
    i32.const 255
    i32.and
    i32.add)

  ;; cold → cold direct call: $open_inventory must be rewritten in archive
  ;; mode (waitTableId + call_indirect); left direct in classic split mode.
  (func $boss_battle_init (type $i_i)
    local.get 0
    i32.const 1000
    i32.mul
    local.get 0
    call $open_inventory
    i32.add)

  (func $save_game (type $i_v)
    i32.const 1024
    local.get 0
    i32.const 4
    i32.mul
    i32.add
    global.get $frame_count
    i32.store)

  (func $load_game (type $i_i)
    i32.const 1024
    local.get 0
    i32.const 4
    i32.mul
    i32.add
    i32.load)

  (func $settings_apply (type $ii_i)
    local.get 0
    i32.const 10
    i32.mul
    local.get 1
    i32.add)

  ;; cold → cold direct call #2: $save_game.
  (func $achievement_unlock (type $ii_i)
    local.get 0
    call $save_game
    local.get 1
    i32.const 1
    i32.add)

  (func $credits_show (type $v_i)
    global.get $frame_count)

  (func $credits_version (type $v_i)
    i32.const 20260420)

  (func $debug_dump (type $i_v)
    i32.const 0
    local.get 0
    i32.store)

  ;; ── exports (thin wrappers so the harness can call everything) ──────

  (func (export "frame_step")         (param i32) (result i32)
    local.get 0 call $frame_step)
  (func (export "entity_update")      (param i32 i32)
    local.get 0 local.get 1 call $entity_update)
  (func (export "rand")               (result i32)
    call $rand)

  (func (export "open_inventory")     (param i32) (result i32)
    local.get 0 call $open_inventory)
  (func (export "boss_battle_init")   (param i32) (result i32)
    local.get 0 call $boss_battle_init)
  (func (export "save_game")          (param i32)
    local.get 0 call $save_game)
  (func (export "load_game")          (param i32) (result i32)
    local.get 0 call $load_game)
  (func (export "settings_apply")     (param i32 i32) (result i32)
    local.get 0 local.get 1 call $settings_apply)
  (func (export "achievement_unlock") (param i32 i32) (result i32)
    local.get 0 local.get 1 call $achievement_unlock)
  (func (export "credits_show")       (result i32)
    call $credits_show)
  (func (export "credits_version")    (result i32)
    call $credits_version)
  (func (export "debug_dump")         (param i32)
    local.get 0 call $debug_dump)

  ;; Exposed for harness assertions on shared state.
  (func (export "frame_count") (result i32) global.get $frame_count)
  (func (export "read_mem")    (param i32) (result i32) local.get 0 i32.load)

  ;; call_indirect dispatcher for type $i_i — lets the harness invoke any
  ;; cold function that matches the signature through the shared table.
  (func (export "dispatch_i_i") (param i32 i32) (result i32)
    local.get 1
    local.get 0
    call_indirect (type $i_i)))
