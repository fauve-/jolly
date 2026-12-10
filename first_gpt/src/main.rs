mod model;

use candle_core::{D, DType, Device, IndexOp, Result as CandleResult, Tensor};
use candle_nn::{AdamW, Optimizer, ParamsAdamW, VarBuilder, VarMap, loss, ops};
use game_engine::{GameState, Location, Order, Power};
use model::{Config, TinyGpt};
use protocol::{
    DecisionSnapshot, Decoder, ResponseBudget, TOKEN_COUNT, Token, TypedResponse, encode_response,
};

const LEARNING_RATE: f64 = 0.01;
const TRAINING_STEPS: usize = 200;

fn next_token_loss(model: &TinyGpt, inputs: &Tensor, targets: &Tensor) -> CandleResult<Tensor> {
    let logits = model.forward(inputs)?;
    let (batch, time, vocab_size) = logits.dims3()?;
    loss::cross_entropy(
        &logits.reshape((batch * time, vocab_size))?,
        &targets.flatten_all()?,
    )
}

fn target_probability(
    model: &TinyGpt,
    inputs: &Tensor,
    position: usize,
    target: Token,
) -> CandleResult<f32> {
    let logits = model.forward(inputs)?.i((0, position))?;
    let probabilities = ops::softmax(&logits, D::Minus1)?;
    probabilities
        .i(target.id().value() as usize)?
        .to_scalar::<f32>()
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

    // Replay the response through the constrained decoder before training on it.
    let mut decoder = Decoder::new(&snapshot, ResponseBudget::new(encoded.len()))?;
    for token in &encoded {
        decoder.push(*token)?;
    }
    assert!(decoder.is_terminal());

    // Shift the response by one token to create next-token inputs and targets.
    let input_values = encoded[..encoded.len() - 1]
        .iter()
        .map(|token| token.value() as u32)
        .collect::<Vec<_>>();
    let target_values = encoded[1..]
        .iter()
        .map(|token| token.value() as u32)
        .collect::<Vec<_>>();
    let inputs = Tensor::from_vec(input_values, (1, encoded.len() - 1), &device)?;
    let targets = Tensor::from_vec(target_values, (1, encoded.len() - 1), &device)?;

    let variables = VarMap::new();
    let builder = VarBuilder::from_varmap(&variables, DType::F32, &device);
    let model = TinyGpt::new(Config::tiny(TOKEN_COUNT), builder)?;
    let mut optimizer = AdamW::new(
        variables.all_vars(),
        ParamsAdamW {
            lr: LEARNING_RATE,
            ..Default::default()
        },
    )?;

    let probability_before = target_probability(&model, &inputs, 0, Token::Hold)?;
    let initial_loss = next_token_loss(&model, &inputs, &targets)?.to_scalar::<f32>()?;

    for _ in 0..TRAINING_STEPS {
        let loss = next_token_loss(&model, &inputs, &targets)?;
        let gradients = loss.backward()?;
        optimizer.step(&gradients)?;
    }

    let probability_after = target_probability(&model, &inputs, 0, Token::Hold)?;
    let final_loss = next_token_loss(&model, &inputs, &targets)?.to_scalar::<f32>()?;

    println!("training sequence: B5 HOLD END");
    println!("HOLD probability before: {probability_before:.6}");
    println!("HOLD probability after:  {probability_after:.6}");
    println!("loss before:             {initial_loss:.6}");
    println!("loss after:              {final_loss:.6}");

    Ok(())
}
