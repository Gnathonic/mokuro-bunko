"""ctc-steps.onnx: a standalone graph that reduces a CTC recognizer's probabilities
[n, T, C] to the steps bunko's decoder uses (ctc::reduce_rows): cls = first argmax
(int32), conf = its probability, blank = probability of class 0. Chained after the
UPSTREAM recognizer, so no modified model has to be hosted.

Needs onnx and onnxruntime: `uv run --with onnx --with onnxruntime python make_ctc_steps.py`."""
from pathlib import Path
import sys
import numpy as np, onnx
from onnx import helper, TensorProto, numpy_helper

out = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(__file__).resolve().parent.parent / "assets/ctc-steps.onnx"
inits = [numpy_helper.from_array(np.array([0], np.int64), "zero"),
         numpy_helper.from_array(np.array([1], np.int64), "one"),
         numpy_helper.from_array(np.array([2], np.int64), "axis")]
nodes = [
    helper.make_node("ArgMax", ["probs"], ["cls64"], axis=2, keepdims=0, select_last_index=0),
    helper.make_node("Cast", ["cls64"], ["cls"], to=TensorProto.INT32),
    helper.make_node("ReduceMax", ["probs"], ["conf"], axes=[2], keepdims=0),
    helper.make_node("Slice", ["probs", "zero", "one", "axis"], ["blank3"]),
    helper.make_node("Squeeze", ["blank3", "axis"], ["blank"]),
]
g = helper.make_graph(nodes, "ctc_steps",
    [helper.make_tensor_value_info("probs", TensorProto.FLOAT, ["n", "T", "C"])],
    [helper.make_tensor_value_info("cls", TensorProto.INT32, ["n", "T"]),
     helper.make_tensor_value_info("conf", TensorProto.FLOAT, ["n", "T"]),
     helper.make_tensor_value_info("blank", TensorProto.FLOAT, ["n", "T"])], inits)
m = helper.make_model(g, opset_imports=[helper.make_opsetid("", 14)], producer_name="mokuro-reader")
m.ir_version = 8
onnx.checker.check_model(m)
onnx.save(m, out)
print(out, out.stat().st_size, "bytes")

import onnxruntime as ort
s = ort.InferenceSession(str(out), providers=["CPUExecutionProvider"])
p = np.random.default_rng(0).random((3, 40, 18710), dtype=np.float32)
p[0, 3, 5] = p[0, 3].max()  # a tie: first index wins
cls, conf, blank = s.run(None, {"probs": p})
assert (cls == p.argmax(2)).all() and np.array_equal(conf, p.max(2)) and np.array_equal(blank, p[:, :, 0])
print("ok")
