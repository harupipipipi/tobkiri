use crate::CalculatorError;
use crate::number::Number;
use ordered_python_compat::pystrip;
use rustpython_parser::{
    Mode, Tok,
    ast::{self, Expr, Mod, Operator, UnaryOp},
    lexer::lex,
    parse_tokens,
};

const MAX_EXPRESSION_LENGTH: usize = 2048;
const MAX_NODES: usize = 128;
const MAX_DEPTH: usize = 32;
const MAX_DELIMITER_DEPTH: usize = 200;

pub(crate) fn parse_and_evaluate(expression: &str) -> Result<Number, CalculatorError> {
    if expression.is_empty() || expression.len() > MAX_EXPRESSION_LENGTH || !expression.is_ascii() {
        return Err(CalculatorError::BoundedText);
    }

    let mut nesting = 0usize;
    let mut tokens = Vec::new();
    for token in lex(pystrip(expression), Mode::Expression) {
        let token = token.map_err(|_| CalculatorError::Syntax)?;
        match token.0 {
            Tok::Lpar | Tok::Lsqb | Tok::Lbrace => {
                nesting += 1;
                if nesting > MAX_DELIMITER_DEPTH {
                    return Err(CalculatorError::Syntax);
                }
            }
            Tok::Rpar | Tok::Rsqb | Tok::Rbrace => {
                nesting = nesting.checked_sub(1).ok_or(CalculatorError::Syntax)?;
            }
            _ => {}
        }
        tokens.push(Ok(token));
    }
    let module = parse_tokens(tokens.into_iter(), Mode::Expression, "<calculator>")
        .map_err(|_| CalculatorError::Syntax)?;
    let Mod::Expression(module) = module else {
        return Err(CalculatorError::Syntax);
    };
    check_node_limit(&module.body)?;
    evaluate(*module.body, 0)
}

fn evaluate(node: Expr, depth: usize) -> Result<Number, CalculatorError> {
    if depth > MAX_DEPTH {
        return Err(CalculatorError::Depth);
    }
    match node {
        Expr::Constant(node) => Number::literal(node.value),
        Expr::UnaryOp(node) => match node.op {
            UnaryOp::UAdd => evaluate(*node.operand, depth + 1),
            UnaryOp::USub => evaluate(*node.operand, depth + 1).map(Number::negated),
            _ => Err(CalculatorError::Syntax),
        },
        Expr::BinOp(node)
            if matches!(
                node.op,
                Operator::Add
                    | Operator::Sub
                    | Operator::Mult
                    | Operator::Div
                    | Operator::FloorDiv
                    | Operator::Mod
                    | Operator::Pow
            ) =>
        {
            let left = evaluate(*node.left, depth + 1)?;
            let right = evaluate(*node.right, depth + 1)?;
            left.binary(node.op, right)
        }
        _ => Err(CalculatorError::Syntax),
    }
}

// CPython counts the Expression root, operators, contexts and argument
// records in ast.walk. It checks that budget even for unsupported syntax.
fn check_node_limit(root: &Expr) -> Result<(), CalculatorError> {
    let mut nodes = 1;
    let mut pending = vec![root];
    while let Some(expression) = pending.pop() {
        nodes += 1 + children(expression, &mut pending);
        if nodes + pending.len() > MAX_NODES {
            return Err(CalculatorError::Nodes);
        }
    }
    Ok(())
}

fn children<'a>(expression: &'a Expr, pending: &mut Vec<&'a Expr>) -> usize {
    match expression {
        Expr::BoolOp(node) => {
            pending.extend(&node.values);
            return 1;
        }
        Expr::NamedExpr(node) => pending.extend([&*node.target, &*node.value]),
        Expr::BinOp(node) => {
            pending.extend([&*node.left, &*node.right]);
            return 1;
        }
        Expr::UnaryOp(node) => {
            pending.push(&node.operand);
            return 1;
        }
        Expr::Lambda(node) => {
            pending.push(&node.body);
            return 1 + argument_nodes(&node.args, pending);
        }
        Expr::IfExp(node) => pending.extend([&*node.test, &*node.body, &*node.orelse]),
        Expr::Dict(node) => {
            pending.extend(node.keys.iter().flatten());
            pending.extend(&node.values);
        }
        Expr::Set(node) => pending.extend(&node.elts),
        Expr::ListComp(node) => {
            pending.push(&node.elt);
            return comprehension_nodes(&node.generators, pending);
        }
        Expr::SetComp(node) => {
            pending.push(&node.elt);
            return comprehension_nodes(&node.generators, pending);
        }
        Expr::DictComp(node) => {
            pending.extend([&*node.key, &*node.value]);
            return comprehension_nodes(&node.generators, pending);
        }
        Expr::GeneratorExp(node) => {
            pending.push(&node.elt);
            return comprehension_nodes(&node.generators, pending);
        }
        Expr::Await(node) => pending.push(&node.value),
        Expr::Yield(node) => pending.extend(node.value.as_deref()),
        Expr::YieldFrom(node) => pending.push(&node.value),
        Expr::Compare(node) => {
            pending.push(&node.left);
            pending.extend(&node.comparators);
            return node.ops.len();
        }
        Expr::Call(node) => {
            pending.push(&node.func);
            pending.extend(&node.args);
            pending.extend(node.keywords.iter().map(|keyword| &keyword.value));
            return node.keywords.len();
        }
        Expr::FormattedValue(node) => {
            pending.push(&node.value);
            pending.extend(node.format_spec.as_deref());
        }
        Expr::JoinedStr(node) => pending.extend(&node.values),
        Expr::Constant(_) => {}
        Expr::Attribute(node) => {
            pending.push(&node.value);
            return 1;
        }
        Expr::Subscript(node) => {
            pending.extend([&*node.value, &*node.slice]);
            return 1;
        }
        Expr::Starred(node) => {
            pending.push(&node.value);
            return 1;
        }
        Expr::Name(_) => return 1,
        Expr::List(node) => {
            pending.extend(&node.elts);
            return 1;
        }
        Expr::Tuple(node) => {
            pending.extend(&node.elts);
            return 1;
        }
        Expr::Slice(node) => {
            pending.extend(node.lower.as_deref());
            pending.extend(node.upper.as_deref());
            pending.extend(node.step.as_deref());
        }
    }
    0
}

fn argument_nodes<'a>(args: &'a ast::Arguments, pending: &mut Vec<&'a Expr>) -> usize {
    for arg in args
        .posonlyargs
        .iter()
        .chain(&args.args)
        .chain(&args.kwonlyargs)
    {
        pending.extend(arg.def.annotation.as_deref());
        pending.extend(arg.default.as_deref());
    }
    for arg in args.vararg.iter().chain(&args.kwarg) {
        pending.extend(arg.annotation.as_deref());
    }
    args.posonlyargs.len()
        + args.args.len()
        + args.kwonlyargs.len()
        + usize::from(args.vararg.is_some())
        + usize::from(args.kwarg.is_some())
}

fn comprehension_nodes<'a>(
    generators: &'a [ast::Comprehension],
    pending: &mut Vec<&'a Expr>,
) -> usize {
    for generator in generators {
        pending.extend([&generator.target, &generator.iter]);
        pending.extend(&generator.ifs);
    }
    generators.len()
}
