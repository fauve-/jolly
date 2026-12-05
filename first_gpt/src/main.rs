use candle_core::{D, DType, Device, IndexOp, Tensor, Var};
use candle_nn::{Optimizer, SGD, loss, ops};
use game_engine::{GameState, Location, Order, Power};
use protocol::{
    DecisionSnapshot, Decoder, ResponseBudget, TOKEN_COUNT, Token, TokenId, TypedResponse,
    encode_response,
};

const LEARNING_RATE: f64 = 0.5;
const TRAINING_STEPS: usize = 200;

fn target_probability(
    weights: &Var,
    current: TokenId,
    target: TokenId,
) -> candle_core::Result<f32> {
    let logits = weights.i(current.value() as usize)?;
    let probabilities = ops::softmax(&logits, D::Minus1)?;
    probabilities.i(target.value() as usize)?.to_scalar::<f32>()
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let device = Device::Cpu;

    // Build one canonical, legal response: B5 HOLD END.
    let snapshot = DecisionSnapshot::movement(&GameState::initial(), Power::Red)?;
    let response = TypedResponse::Movement(vec![Order::Hold { at: Location::B5 }]);
    let encoded = encode_response(&snapshot, &response)?;

    assert_eq!(
        encoded,
        vec![Token::B5.id(), Token::Hold.id(), Token::End.id()]
    );

    let current = encoded[0];
    let target = encoded[1];

    // Confirm HOLD is legal after the B5 prefix.
    let mut decoder = Decoder::new(&snapshot, ResponseBudget::new(encoded.len()))?;
    decoder.push(current)?;
    assert!(decoder.valid_next_tokens().contains(target.token()));

    // Each row contains next-token logits for one current token.
    // Zeros give every token an initial probability of 1 / TOKEN_COUNT.
    let weights = Var::zeros((TOKEN_COUNT, TOKEN_COUNT), DType::F32, &device)?;
    let targets = Tensor::new(&[target.value() as u32], &device)?;
    let mut optimizer = SGD::new(vec![weights.clone()], LEARNING_RATE)?;

    let probability_before = target_probability(&weights, current, target)?;

    for _ in 0..TRAINING_STEPS {
        // Select B5's row, measure error against HOLD, then update the table.
        let logits = weights.i(current.value() as usize)?.unsqueeze(0)?;
        let loss = loss::cross_entropy(&logits, &targets)?;
        let gradients = loss.backward()?;
        optimizer.step(&gradients)?;
    }

    let probability_after = target_probability(&weights, current, target)?;
    let final_logits = weights.i(current.value() as usize)?.unsqueeze(0)?;
    let final_loss = loss::cross_entropy(&final_logits, &targets)?.to_scalar::<f32>()?;

    println!(
        "training transition: {} -> {}",
        current.token(),
        target.token()
    );
    println!("target probability before: {probability_before:.6}");
    println!("target probability after:  {probability_after:.6}");
    println!("final loss:                {final_loss:.6}");

    Ok(())
}
