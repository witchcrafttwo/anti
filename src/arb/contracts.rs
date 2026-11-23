use alloy::{primitives::U256, sol};

sol! {
    #[sol(rpc)]
    interface IMulticall3 {
        struct Call3 {
            address target;
            bool allowFailure;
            bytes callData;
        }

        struct Result {
            bool success;
            bytes returnData;
        }

        function aggregate3(Call3[] calldata calls) external payable returns (Result[] memory returnData);
    }

    #[sol(rpc)]
    interface IUniswapV3Factory {
        function getPool(address tokenA, address tokenB, uint24 fee) external view returns (address pool);
    }

    #[sol(rpc)]
    interface IUniswapV3Pool {
        function token0() external view returns (address);
        function token1() external view returns (address);
        function fee() external view returns (uint24);
        function liquidity() external view returns (uint128);
        function slot0() external view returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            uint8 feeProtocol,
            bool unlocked
        );
    }

    #[sol(rpc)]
    interface IUniswapV3QuoterV2 {
        struct QuoteExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            uint256 amountIn;
            uint24 fee;
            uint160 sqrtPriceLimitX96;
        }

        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external
            returns (
                uint256 amountOut,
                uint160 sqrtPriceX96After,
                uint32 initializedTicksCrossed,
                uint256 gasEstimate
            );
    }

    #[sol(rpc)]
    interface IAeroCLFactory {
        function getPool(address tokenA, address tokenB, int24 tickSpacing) external view returns (address pool);
    }

    #[sol(rpc)]
    interface IAeroCLQuoterV2 {
        struct QuoteExactInputSingleParams {
            address tokenIn;
            address tokenOut;
            uint256 amountIn;
            int24 tickSpacing;
            uint160 sqrtPriceLimitX96;
        }

        function quoteExactInputSingle(QuoteExactInputSingleParams memory params)
            external
            returns (
                uint256 amountOut,
                uint160 sqrtPriceX96After,
                uint32 initializedTicksCrossed,
                uint256 gasEstimate
            );
    }

    #[sol(rpc)]
    interface IAeroV2Factory {
        function getPool(address tokenA, address tokenB, bool stable) external view returns (address pool);
        function getFee(address pool, bool stable) external view returns (uint256);
    }

    #[sol(rpc)]
    interface IAeroV2Pool {
        function token0() external view returns (address);
        function token1() external view returns (address);
        function getReserves() external view returns (uint256 _reserve0, uint256 _reserve1, uint256 _blockTimestampLast);
        function getAmountOut(uint256 amountIn, address tokenIn) external view returns (uint256);
    }
}

/// Decodes `sqrtPriceX96` (word 0) and `tick` (word 1) directly from raw `slot0()` return bytes.
/// Works identically across Uniswap V3, PancakeSwap V3, SushiSwap V3, and Aerodrome Slipstream CL
/// regardless of whether word 5 (`feeProtocol`) is `uint8`, `uint32`, or omitted.
pub fn decode_slot0_raw(return_data: &[u8]) -> Option<(U256, i32)> {
    if return_data.len() < 64 {
        return None;
    }
    let sqrt_price_x96 = U256::from_be_slice(&return_data[0..32]);
    // Signed int24 sign-extended to 256-bit big-endian -> lowest 4 bytes form valid signed i32
    let tick_bytes: [u8; 4] = return_data[60..64].try_into().ok()?;
    let tick = i32::from_be_bytes(tick_bytes);
    Some((sqrt_price_x96, tick))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_slot0_positive_and_negative_ticks() {
        let mut buf = vec![0u8; 192]; // 6 words (e.g. CL pool without feeProtocol)
        let sqrt_p = U256::from(1u128 << 96);
        buf[0..32].copy_from_slice(&sqrt_p.to_be_bytes::<32>());
        // Negative tick: -1000 sign-extended in two's complement
        for b in &mut buf[32..60] {
            *b = 0xff;
        }
        buf[60..64].copy_from_slice(&(-1000i32).to_be_bytes());

        let (decoded_p, decoded_tick) = decode_slot0_raw(&buf).unwrap();
        assert_eq!(decoded_p, sqrt_p);
        assert_eq!(decoded_tick, -1000);
    }
}
