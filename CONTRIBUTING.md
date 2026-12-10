# 기여 안내

P2PS에 관심 가져 줘서 고마워요.

## 라이선스

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.

(따로 밝히지 않는 한, 이 프로젝트에 넣으려고 제출한 기여는 Apache-2.0 라이선스에서 정의한 대로
위의 이중 라이선스(`MIT OR Apache-2.0`)로, 추가 조건 없이 제공되는 것으로 봐요.)

CLA(기여자 라이선스 계약)는 쓰지 않아요.

## 보안

- 저장소에 접근하는 모든 사람은 **GitHub 2단계 인증**을 켜 주세요.
- 비밀값(서명 키, 토큰 등)은 코드·저장소에 넣지 않아요. 필요하면 GitHub Actions 암호화 비밀값만 써요.
- 실측 로그(`p2ps-log-*.txt`)에는 공인 IP가 들어 있어서 저장소에 올리지 않아요.

## 개발

```sh
cargo test --workspace
cargo build --release -p p2ps-cli
```

Rust 버전은 `rust-toolchain.toml`에 고정돼 있어요.
