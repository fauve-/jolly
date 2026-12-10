mod model;

use std::error::Error;

use candle_core::{D, DType, Device, IndexOp, Result as CandleResult, Tensor};
use candle_nn::{AdamW, Optimizer, ParamsAdamW, VarBuilder, VarMap, loss, ops};
use game_engine::{
    GameState, Location, Order, Phase, Power, adjudicate, apply_adjustments, apply_movement,
};
use model::{Config, TinyGpt};
use protocol::{
    DecisionSnapshot, Decoder, ResponseBudget, TOKEN_COUNT, TokenId, TokenMask, TypedResponse,
    encode_observation, encode_response,
};

const LEARNING_RATE: f64 = 0.01;
const TRAINING_STEPS: usize = 600;
const OVERFIT_RESPONSE_BUDGET: usize = 16;
const GAME_RESPONSE_BUDGET: usize = 64;

type AnyResult<T> = std::result::Result<T, Box<dyn Error>>;

struct TrainingExample {
    name: &'static str,
    snapshot: DecisionSnapshot,
    desired_response: Vec<TokenId>,
    inputs: Tensor,
    targets: Tensor,
    response_start: usize,
}

impl TrainingExample {
    fn new(
        name: &'static str,
        snapshot: DecisionSnapshot,
        response: TypedResponse,
        device: &Device,
    ) -> AnyResult<Self> {
        let observation = encode_observation(&snapshot)?;
        let desired_response = encode_response(&snapshot, &response)?;

        // Verify the demonstration follows the same constraints used at generation time.
        let mut decoder = Decoder::new(&snapshot, ResponseBudget::new(OVERFIT_RESPONSE_BUDGET))?;
        for token in &desired_response {
            decoder.push(*token)?;
        }
        assert!(decoder.is_terminal());

        let mut sequence = observation.clone();
        sequence.extend_from_slice(&desired_response);
        let input_values = sequence[..sequence.len() - 1]
            .iter()
            .map(|token| token.value() as u32)
            .collect::<Vec<_>>();
        let target_values = sequence[1..]
            .iter()
            .map(|token| token.value() as u32)
            .collect::<Vec<_>>();
        let inputs = Tensor::from_vec(input_values, (1, sequence.len() - 1), device)?;
        let targets = Tensor::from_vec(target_values, (1, sequence.len() - 1), device)?;

        // The final observation token predicts the first response token.
        let response_start = observation.len() - 1;
        assert_eq!(response_start + desired_response.len(), inputs.dim(1)?);

        Ok(Self {
            name,
            snapshot,
            desired_response,
            inputs,
            targets,
            response_start,
        })
    }
}

fn response_loss(model: &TinyGpt, example: &TrainingExample) -> CandleResult<Tensor> {
    let logits = model.forward(&example.inputs)?;
    let response_logits =
        logits.narrow(1, example.response_start, example.desired_response.len())?;
    let targets =
        example
            .targets
            .narrow(1, example.response_start, example.desired_response.len())?;
    loss::cross_entropy(
        &response_logits.reshape((example.desired_response.len(), TOKEN_COUNT))?,
        &targets.flatten_all()?,
    )
}

fn combined_loss(model: &TinyGpt, examples: &[TrainingExample]) -> CandleResult<Tensor> {
    let mut total = response_loss(model, &examples[0])?;
    for example in &examples[1..] {
        total = (total + response_loss(model, example)?)?;
    }
    total / examples.len() as f64
}

fn response_probabilities(model: &TinyGpt, example: &TrainingExample) -> CandleResult<Vec<f32>> {
    // Each response logit is evaluated with the preceding desired tokens supplied.
    let logits = model.forward(&example.inputs)?.narrow(
        1,
        example.response_start,
        example.desired_response.len(),
    )?;
    let probabilities = ops::softmax(&logits, D::Minus1)?;

    example
        .desired_response
        .iter()
        .enumerate()
        .map(|(position, token)| {
            probabilities
                .i((0, position, token.value() as usize))?
                .to_scalar::<f32>()
        })
        .collect()
}

fn greedy_token(logits: &[f32], allowed: &TokenMask) -> Option<TokenId> {
    allowed
        .tokens()
        .max_by(|left, right| {
            logits[left.id().value() as usize].total_cmp(&logits[right.id().value() as usize])
        })
        .map(|token| token.id())
}

fn generate_response(
    model: &TinyGpt,
    snapshot: &DecisionSnapshot,
    device: &Device,
    response_budget: usize,
) -> AnyResult<(Vec<TokenId>, TypedResponse)> {
    let mut context = encode_observation(snapshot)?;
    let mut decoder = Decoder::new(snapshot, ResponseBudget::new(response_budget))?;

    while !decoder.is_terminal() {
        let values = context
            .iter()
            .map(|token| token.value() as u32)
            .collect::<Vec<_>>();
        let input = Tensor::from_vec(values, (1, context.len()), device)?;
        let logits = model
            .forward(&input)?
            .i((0, context.len() - 1))?
            .to_vec1::<f32>()?;
        let next = greedy_token(&logits, &decoder.valid_next_tokens())
            .expect("a nonterminal decoder must have a legal continuation");

        decoder.push(next)?;
        context.push(next);
    }

    let generated = decoder.prefix().to_vec();
    let response = decoder.finish()?;
    Ok((generated, response))
}

fn display_tokens(tokens: &[TokenId]) -> String {
    tokens
        .iter()
        .map(|token| token.token().to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

fn play_movement_phase(model: &TinyGpt, device: &Device, state: &mut GameState) -> AnyResult<()> {
    let mut submitted = Vec::new();

    // Every power observes the same unresolved state before any order is applied.
    for power in Power::ALL {
        let snapshot = DecisionSnapshot::movement(state, power)?;
        let (tokens, response) = generate_response(model, &snapshot, device, GAME_RESPONSE_BUDGET)?;
        let TypedResponse::Movement(orders) = response else {
            return Err(
                std::io::Error::other("movement snapshot produced another response type").into(),
            );
        };

        println!("  {power:?}: {}", display_tokens(&tokens));
        submitted.extend(orders);
    }

    let result = adjudicate(state, &submitted);
    if !result.rejected_orders.is_empty() {
        return Err(std::io::Error::other(format!(
            "protocol-generated orders were rejected: {:?}",
            result.rejected_orders
        ))
        .into());
    }
    apply_movement(state, result);
    Ok(())
}

fn play_adjustment_phase(model: &TinyGpt, device: &Device, state: &mut GameState) -> AnyResult<()> {
    let mut submitted = Vec::new();

    for power in Power::ALL {
        let snapshot = DecisionSnapshot::adjustment(state, power)?;
        let (tokens, response) = generate_response(model, &snapshot, device, GAME_RESPONSE_BUDGET)?;
        let TypedResponse::Adjustment(adjustment) = response else {
            return Err(std::io::Error::other(
                "adjustment snapshot produced another response type",
            )
            .into());
        };

        println!("  {power:?}: {}", display_tokens(&tokens));
        submitted.extend(adjustment.adjustments(power));
    }

    let results = apply_adjustments(state, &submitted);
    if results.iter().any(|result| !result.applied) {
        return Err(std::io::Error::other(format!(
            "protocol-generated adjustments were rejected: {results:?}"
        ))
        .into());
    }
    Ok(())
}

fn play_game(model: &TinyGpt, device: &Device) -> AnyResult<()> {
    let mut state = GameState::initial();

    while !state.is_finished() {
        println!(
            "\n{:?} year {}\n{}",
            state.phase(),
            state.year(),
            state.board_state_string()
        );
        match state.phase() {
            Phase::Spring | Phase::Autumn => play_movement_phase(model, device, &mut state)?,
            Phase::Winter => play_adjustment_phase(model, device, &mut state)?,
        }
    }

    println!("\nfinal board:\n{}", state.board_state_string());
    println!(
        "outcome: {:?}",
        state.outcome().expect("finished game has an outcome")
    );
    Ok(())
}

fn overfit(device: &Device) -> AnyResult<()> {
    let hold = TrainingExample::new(
        "initial board",
        DecisionSnapshot::movement(
            &GameState::empty(Phase::Spring, 1)
                .with_unit(Location::C3, Power::Red)
                .with_unit(Location::A1, Power::Green),
            Power::Red,
        )?,
        TypedResponse::Movement(vec![Order::Hold { at: Location::C3 }]),
        device,
    )?;
    let move_from_c3 = TrainingExample::new(
        "red army at C3",
        DecisionSnapshot::movement(
            &GameState::empty(Phase::Spring, 1).with_unit(Location::C3, Power::Red),
            Power::Red,
        )?,
        TypedResponse::Movement(vec![Order::Move {
            from: Location::C3,
            to: Location::C4,
        }]),
        device,
    )?;
    let examples = [hold, move_from_c3];

    let variables = VarMap::new();
    let builder = VarBuilder::from_varmap(&variables, DType::F32, device);
    let model = TinyGpt::new(Config::tiny(TOKEN_COUNT), builder)?;
    let mut optimizer = AdamW::new(
        variables.all_vars(),
        ParamsAdamW {
            lr: LEARNING_RATE,
            ..Default::default()
        },
    )?;

    let probabilities_before = examples
        .iter()
        .map(|example| response_probabilities(&model, example))
        .collect::<CandleResult<Vec<_>>>()?;
    let initial_loss = combined_loss(&model, &examples)?.to_scalar::<f32>()?;

    for _ in 0..TRAINING_STEPS {
        let loss = combined_loss(&model, &examples)?;
        let gradients = loss.backward()?;
        optimizer.step(&gradients)?;
    }

    let final_loss = combined_loss(&model, &examples)?.to_scalar::<f32>()?;
    println!("response loss: {initial_loss:.6} -> {final_loss:.6}");

    for (example, probabilities_before) in examples.iter().zip(probabilities_before) {
        let probabilities_after = response_probabilities(&model, example)?;
        let (generated, _) =
            generate_response(&model, &example.snapshot, device, OVERFIT_RESPONSE_BUDGET)?;
        println!("{}:", example.name);
        println!("  token probabilities (before -> after):");
        for ((token, before), after) in example
            .desired_response
            .iter()
            .zip(probabilities_before)
            .zip(probabilities_after)
        {
            println!("    {} {before:.6} -> {after:.6}", token.token());
        }
        println!("  desired:   {}", display_tokens(&example.desired_response));
        println!("  generated: {}", display_tokens(&generated));
        assert_eq!(generated, example.desired_response);
    }

    Ok(())
}

fn main() -> AnyResult<()> {
    // Keep CPU builds lightweight; `--features cuda` selects the first CUDA device.
    #[cfg(feature = "cuda")]
    let device = Device::new_cuda(0)?;
    #[cfg(not(feature = "cuda"))]
    let device = Device::Cpu;

    println!("device: {device:?}");
    if std::env::args().nth(1).as_deref() == Some("overfit") {
        return overfit(&device);
    }

    let variables = VarMap::new();
    let builder = VarBuilder::from_varmap(&variables, DType::F32, &device);
    let model = TinyGpt::new(Config::tiny(TOKEN_COUNT), builder)?;
    play_game(&model, &device)
}

#[cfg(test)]
mod tests {
    use candle_core::{Device, IndexOp, Result};
    use game_engine::{GameState, Location, Order, Power};
    use protocol::{DecisionSnapshot, TOKEN_COUNT, Token, TokenMask, TypedResponse};

    use super::{TrainingExample, greedy_token};

    #[test]
    fn greedy_selection_ignores_disallowed_logits() {
        let mut allowed = TokenMask::empty();
        allowed.insert(Token::Hold);
        allowed.insert(Token::Move);
        let mut logits = vec![0.0; TOKEN_COUNT];
        logits[Token::End.id().value() as usize] = 100.0;
        logits[Token::Hold.id().value() as usize] = 1.0;
        logits[Token::Move.id().value() as usize] = 2.0;

        assert_eq!(greedy_token(&logits, &allowed), Some(Token::Move.id()));
    }

    #[test]
    fn response_loss_includes_the_first_response_token() -> Result<()> {
        let device = Device::Cpu;
        let example = TrainingExample::new(
            "test",
            DecisionSnapshot::movement(&GameState::initial(), Power::Red).unwrap(),
            TypedResponse::Movement(vec![Order::Hold { at: Location::B5 }]),
            &device,
        )
        .unwrap();

        let input = example
            .inputs
            .i((0, example.response_start))?
            .to_scalar::<u32>()?;
        let target = example
            .targets
            .i((0, example.response_start))?
            .to_scalar::<u32>()?;
        assert_eq!(input, Token::Orders.id().value() as u32);
        assert_eq!(target, Token::B5.id().value() as u32);
        Ok(())
    }
}
