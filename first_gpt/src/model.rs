use candle_core::{DType, Device, Result, Tensor};
use candle_nn::{
    Embedding, LayerNorm, Linear, Module, VarBuilder, embedding, layer_norm, linear,
    linear_no_bias, ops,
};

const LAYER_NORM_EPSILON: f64 = 1e-5;

#[derive(Clone, Copy, Debug)]
pub struct Config {
    pub vocab_size: usize,
    pub max_sequence_length: usize,
    pub embedding_width: usize,
    pub attention_heads: usize,
    pub mlp_width: usize,
}

impl Config {
    pub const fn tiny(vocab_size: usize) -> Self {
        Self {
            vocab_size,
            max_sequence_length: 512,
            embedding_width: 64,
            attention_heads: 4,
            mlp_width: 256,
        }
    }
}

#[derive(Debug)]
struct CausalSelfAttention {
    query: Linear,
    key: Linear,
    value: Linear,
    output: Linear,
    attention_heads: usize,
    head_width: usize,
}

impl CausalSelfAttention {
    fn new(config: Config, variables: VarBuilder<'_>) -> Result<Self> {
        if !config
            .embedding_width
            .is_multiple_of(config.attention_heads)
        {
            candle_core::bail!(
                "embedding width {} must be divisible by {} attention heads",
                config.embedding_width,
                config.attention_heads
            );
        }

        Ok(Self {
            query: linear(
                config.embedding_width,
                config.embedding_width,
                variables.pp("query"),
            )?,
            key: linear(
                config.embedding_width,
                config.embedding_width,
                variables.pp("key"),
            )?,
            value: linear(
                config.embedding_width,
                config.embedding_width,
                variables.pp("value"),
            )?,
            output: linear(
                config.embedding_width,
                config.embedding_width,
                variables.pp("output"),
            )?,
            attention_heads: config.attention_heads,
            head_width: config.embedding_width / config.attention_heads,
        })
    }

    fn split_heads(&self, tensor: Tensor, batch: usize, time: usize) -> Result<Tensor> {
        tensor
            .reshape((batch, time, self.attention_heads, self.head_width))?
            .transpose(1, 2)?
            .contiguous()
    }

    fn causal_mask(time: usize, dtype: DType, device: &Device) -> Result<Tensor> {
        let mut values = vec![0f32; time * time];
        for row in 0..time {
            for column in row + 1..time {
                values[row * time + column] = f32::NEG_INFINITY;
            }
        }
        Tensor::from_vec(values, (1, 1, time, time), device)?.to_dtype(dtype)
    }

    fn forward(&self, input: &Tensor) -> Result<Tensor> {
        let (batch, time, embedding_width) = input.dims3()?;
        let query = self.split_heads(self.query.forward(input)?, batch, time)?;
        let key = self.split_heads(self.key.forward(input)?, batch, time)?;
        let value = self.split_heads(self.value.forward(input)?, batch, time)?;

        let transposed_key = key.transpose(2, 3)?.contiguous()?;
        let scores = query.matmul(&transposed_key)?;
        let scores = (scores / (self.head_width as f64).sqrt())?;
        let mask = Self::causal_mask(time, scores.dtype(), scores.device())?;
        let scores = scores.broadcast_add(&mask)?.contiguous()?;
        let attention = ops::softmax_last_dim(&scores)?;

        let context = attention
            .matmul(&value)?
            .transpose(1, 2)?
            .contiguous()?
            .reshape((batch, time, embedding_width))?;
        self.output.forward(&context)
    }
}

#[derive(Debug)]
struct TransformerBlock {
    attention_norm: LayerNorm,
    attention: CausalSelfAttention,
    mlp_norm: LayerNorm,
    mlp_up: Linear,
    mlp_down: Linear,
}

impl TransformerBlock {
    fn new(config: Config, variables: VarBuilder<'_>) -> Result<Self> {
        Ok(Self {
            attention_norm: layer_norm(
                config.embedding_width,
                LAYER_NORM_EPSILON,
                variables.pp("attention_norm"),
            )?,
            attention: CausalSelfAttention::new(config, variables.pp("attention"))?,
            mlp_norm: layer_norm(
                config.embedding_width,
                LAYER_NORM_EPSILON,
                variables.pp("mlp_norm"),
            )?,
            mlp_up: linear(
                config.embedding_width,
                config.mlp_width,
                variables.pp("mlp_up"),
            )?,
            mlp_down: linear(
                config.mlp_width,
                config.embedding_width,
                variables.pp("mlp_down"),
            )?,
        })
    }

    fn forward(&self, input: &Tensor) -> Result<Tensor> {
        let attention = self
            .attention
            .forward(&self.attention_norm.forward(input)?)?;
        let hidden = (input + attention)?;

        let mlp = self
            .mlp_up
            .forward(&self.mlp_norm.forward(&hidden)?)?
            .gelu_erf()?;
        let mlp = self.mlp_down.forward(&mlp)?;
        hidden + mlp
    }
}

#[derive(Debug)]
pub struct TinyGpt {
    token_embedding: Embedding,
    position_embedding: Embedding,
    block: TransformerBlock,
    final_norm: LayerNorm,
    vocabulary_projection: Linear,
    config: Config,
}

impl TinyGpt {
    pub fn new(config: Config, variables: VarBuilder<'_>) -> Result<Self> {
        if config.vocab_size == 0
            || config.max_sequence_length == 0
            || config.embedding_width == 0
            || config.attention_heads == 0
            || config.mlp_width == 0
        {
            candle_core::bail!("model dimensions must be nonzero");
        }

        Ok(Self {
            token_embedding: embedding(
                config.vocab_size,
                config.embedding_width,
                variables.pp("token_embedding"),
            )?,
            position_embedding: embedding(
                config.max_sequence_length,
                config.embedding_width,
                variables.pp("position_embedding"),
            )?,
            block: TransformerBlock::new(config, variables.pp("block"))?,
            final_norm: layer_norm(
                config.embedding_width,
                LAYER_NORM_EPSILON,
                variables.pp("final_norm"),
            )?,
            vocabulary_projection: linear_no_bias(
                config.embedding_width,
                config.vocab_size,
                variables.pp("vocabulary_projection"),
            )?,
            config,
        })
    }

    pub fn forward(&self, token_ids: &Tensor) -> Result<Tensor> {
        if token_ids.dtype() != DType::U32 {
            candle_core::bail!("token IDs must have dtype U32");
        }
        let (batch, time) = token_ids.dims2()?;
        if batch == 0 || time == 0 {
            candle_core::bail!("token IDs must have nonzero batch and time dimensions");
        }
        if time > self.config.max_sequence_length {
            candle_core::bail!(
                "sequence length {time} exceeds maximum {}",
                self.config.max_sequence_length
            );
        }

        let positions = Tensor::arange(0u32, time as u32, token_ids.device())?;
        let tokens = self.token_embedding.forward(token_ids)?;
        let positions = self.position_embedding.forward(&positions)?;
        let hidden = tokens.broadcast_add(&positions)?;
        let hidden = self.block.forward(&hidden)?;
        let hidden = self.final_norm.forward(&hidden)?;
        self.vocabulary_projection.forward(&hidden)
    }
}

#[cfg(test)]
mod tests {
    use candle_core::{Device, IndexOp, Result, Tensor};
    use candle_nn::{VarBuilder, VarMap};
    use protocol::{TOKEN_COUNT, Token};

    use super::{Config, TinyGpt};

    fn model(device: &Device) -> Result<TinyGpt> {
        let variables = VarMap::new();
        let builder = VarBuilder::from_varmap(&variables, candle_core::DType::F32, device);
        TinyGpt::new(Config::tiny(TOKEN_COUNT), builder)
    }

    #[test]
    fn forward_preserves_batch_and_time_dimensions() -> Result<()> {
        let device = Device::Cpu;
        let model = model(&device)?;
        let input = Tensor::new(
            &[
                [
                    Token::Bos.id().value() as u32,
                    Token::Red.id().value() as u32,
                    Token::Spring.id().value() as u32,
                    Token::Year1.id().value() as u32,
                ],
                [
                    Token::Bos.id().value() as u32,
                    Token::Blue.id().value() as u32,
                    Token::Autumn.id().value() as u32,
                    Token::Year2.id().value() as u32,
                ],
            ],
            &device,
        )?;

        let logits = model.forward(&input)?;
        assert_eq!(logits.dims(), &[2, 4, TOKEN_COUNT]);
        Ok(())
    }

    #[test]
    fn later_tokens_cannot_change_earlier_logits() -> Result<()> {
        let device = Device::Cpu;
        let model = model(&device)?;
        let first = Tensor::new(
            &[[
                Token::Bos.id().value() as u32,
                Token::Red.id().value() as u32,
                Token::Spring.id().value() as u32,
                Token::Year1.id().value() as u32,
            ]],
            &device,
        )?;
        let changed_last_token = Tensor::new(
            &[[
                Token::Bos.id().value() as u32,
                Token::Red.id().value() as u32,
                Token::Spring.id().value() as u32,
                Token::Autumn.id().value() as u32,
            ]],
            &device,
        )?;

        let first_logits = model.forward(&first)?;
        let changed_logits = model.forward(&changed_last_token)?;
        let earlier_difference = (first_logits.i((.., ..3, ..))?
            - changed_logits.i((.., ..3, ..))?)?
        .abs()?
        .max_all()?
        .to_scalar::<f32>()?;
        let last_difference = (first_logits.i((.., 3, ..))? - changed_logits.i((.., 3, ..))?)?
            .abs()?
            .max_all()?
            .to_scalar::<f32>()?;

        assert!(
            earlier_difference < 1e-6,
            "difference was {earlier_difference}"
        );
        assert!(
            last_difference > 1e-6,
            "last-position logits did not change"
        );
        Ok(())
    }
}
