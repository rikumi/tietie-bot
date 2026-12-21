//! /count evaluates a calculator expression with numbat and turns the number
//! into Minecraft stack units.

use tietie_bot::commands::count::eval_mc_count;

#[test]
fn count_evaluates_arithmetic() {
    assert_eq!(eval_mc_count("/count 64*27+1").as_deref(), Some("1盒 零1个"));
    assert_eq!(eval_mc_count("/count 2^10").as_deref(), Some("16组"));
    assert_eq!(eval_mc_count("/count sqrt(4096)").as_deref(), Some("1组"));
    assert_eq!(eval_mc_count("/count 0").as_deref(), Some("什么也没有！"));
    // Underscore is kept: numbat names and digit separators use it.
    assert_eq!(eval_mc_count("/count golden_ratio").as_deref(), Some("2个"));
    assert_eq!(eval_mc_count("/count 1_000").as_deref(), Some("15组 零40个"));
}

#[test]
fn count_honours_the_stack_size_prefix() {
    // 32 items per stack: 64 items is two stacks.
    assert_eq!(eval_mc_count("/count #32 64").as_deref(), Some("2组"));
    assert_eq!(eval_mc_count("/count #32 63").as_deref(), Some("1组 零31个"));
}

#[test]
fn count_rejects_input_that_is_not_a_calculator_expression() {
    // Deep nesting overflows numbat's parser stack, so it is refused. 40
    // levels stays under the length limit and is rejected for its depth.
    let deep = format!("/count {}1{}", "(".repeat(40), ")".repeat(40));
    assert_eq!(eval_mc_count(&deep), None);
    // A long expression is refused for its length.
    let long = format!("/count {}1", "1+".repeat(80));
    assert_eq!(eval_mc_count(&long), None);
    // Statement keywords would mutate the shared interpreter.
    assert_eq!(eval_mc_count("/count let x = 5"), None);
    assert_eq!(eval_mc_count("/count use prelude"), None);
    // No printing or clock/random access from a chat command.
    assert_eq!(eval_mc_count("/count print(1)"), None);
    assert_eq!(eval_mc_count("/count now()"), None);
    assert_eq!(eval_mc_count("/count random()"), None);
}

#[test]
fn count_does_not_leak_state_between_expressions() {
    // A refused statement must leave the shared interpreter untouched.
    assert_eq!(eval_mc_count("/count let x = 5"), None);
    assert_eq!(eval_mc_count("/count x + 1"), None);
    assert_eq!(eval_mc_count("/count 1+1").as_deref(), Some("2个"));
}

#[test]
fn count_rejects_non_finite_results() {
    assert_eq!(eval_mc_count("/count 1/0"), None);
    assert_eq!(eval_mc_count("/count 10^1000"), None);
}

#[test]
fn count_refuses_functions_that_never_terminate() {
    // numbat's gcd is f64 recursion over mod: 3^700 overflows to inf, the
    // remainder is NaN, and the recursion never reaches its base case. It
    // would spin forever holding the shared interpreter.
    assert_eq!(eval_mc_count("/count gcd(2^700, 3^700)"), None);
    assert_eq!(eval_mc_count("/count lcm(2^700, 3^700)"), None);
    // Ordinary inputs still work, and so does mod on its own.
    assert_eq!(eval_mc_count("/count gcd(60, 42)"), None);
    assert_eq!(eval_mc_count("/count mod(7, 3)").as_deref(), Some("1个"));
}
