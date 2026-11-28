KubeMetal sample smoke dataset
==============================

This directory was created by KubeMetal's "Create sample dataset" action.

It is a PIPELINE SMOKE SAMPLE, not real training data: 12 training lines and
4 validation lines of short question/answer text about KubeMetal itself. It only
proves that the fine-tune path (data loading -> mlx_lm.lora / mlx_vlm.lora ->
adapter staging -> promotion) runs end to end. An adapter trained on it is not
useful for anything else.

Format: one JSON object per line with a "text" field.
  train.jsonl - required by every runtime
  valid.jsonl - required by the text runtime (mlx-lm)

To train on your own data, create another directory under your home folder with
the same files and point the fine-tune data path at it. KubeMetal never
overwrites this directory; delete it yourself if you no longer need it.

이 디렉터리는 파이프라인 스모크 테스트용 샘플이며 실제 학습 데이터가 아닙니다.
